//! Spawn's side of a node delivery binding: the transport adapter between
//! the node's claimed delivery and a fed agent that takes input on its stdin
//! from its feeder (agy between its turns, Claude and Codex mid-turn too) or,
//! for agy, before its next model call (the PreInvocation hook). The agent
//! is agy, Claude or Codex ([`Transcripts`]); each is judged by its own
//! record only.
//!
//! The node owns the queue and the claims. This adapter holds at most one
//! offer per zooid in a private sidecar beside the zooid's other state, and
//! answers the node's two calls:
//!
//! - `deliver`: the report is written as `prepared` and the answer is
//!   `pending`. Nothing is handed to the provider by this call. A new
//!   delivery for a run whose custody was fenced is not written at all and
//!   answers `refused_before_prepare`: this call prepared nothing, which is
//!   not a claim that the delivery was never handed off.
//! - `lookup`: `accepted` only on the provider's own record that the
//!   presented text reached a model call: agy's input to a model call
//!   ([`presented_step`]), or Claude's session transcript holding
//!   the offer's delivery line and then an answer
//!   ([`super::claude_feed::presented_at`]);
//!   `pending` while the live binding may still hand it off; on a lookup for
//!   the explicitly replaced predecessor, `not_submitted` from a durable
//!   `prepared` record, or from a hook offer of a fenced run that agy's record
//!   shows cut off by a checkpoint before any model call read it
//!   ([`interrupted_step`]) or clipped before its nonce ([`clipped_hook`]).
//!   A reaped Claude, Codex or agy run's matched quota refusal
//!   also leaves a withdrawn offer for the successor. Each decision is
//!   recorded under the lock. Other ambiguous offers stay held. So
//!   `not_submitted` means the exact text never reached a model call, not that
//!   it was never written: the node offers it again, which may repeat it.
//!
//! Every transition runs under one flock (`<name>.offer.lock`), which both
//! producers take too: the feeder ([`Handoff::hand_off`] with
//! [`Path::Stdin`]) and the PreInvocation hook ([`Path::Hook`]). The
//! intent to hand off (`handing`) is written and synced before the text
//! leaves this process, so a crash after it is ambiguous and stays held.
//! The sidecar also carries whether the agent is idle, stamped by its hooks:
//! the Stop hook when agy's loop ended with every background task done, the
//! PreInvocation hook when a model call is about to run.

mod carry;

use anyhow::{bail, Context, Result};
use std::io::Write as _;
use std::path::{Path as FsPath, PathBuf};
use triblespace::prelude::Id;

/// Where an offer was handed to the provider.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Path {
    /// Written to the agent's input as a user event, between turns.
    Stdin,
    /// Injected by the PreInvocation hook as a system message, before a model
    /// call that proceeds.
    Hook,
}

impl Path {
    fn label(self) -> &'static str {
        match self {
            Self::Stdin => "stdin",
            Self::Hook => "hook",
        }
    }
    fn parse(text: &str) -> Option<Self> {
        match text {
            "stdin" => Some(Self::Stdin),
            "hook" => Some(Self::Hook),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OfferState {
    /// Written, never handed off.
    Prepared,
    /// The intent to hand it off was recorded; it may have been presented.
    Handing(Path),
    /// The node may offer it again. It was never handed off, agy's
    /// checkpoint interrupted the hook, or a reaped provider's
    /// final record ties a quota refusal to this input without a retry.
    Withdrawn,
    /// The observer acknowledged every Message directly. No provider
    /// turn or non-submission is implied. The next offer may replace it.
    Handled,
    /// The provider's record shows it presented, at this turn.
    Accepted(String),
}

/// One offer: the node's delivery for one binding, the run and conversation
/// that binding is, and where that run's part of the conversation starts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Offer {
    pub delivery: Id,
    pub binding: Id,
    pub run: Id,
    pub conversation: String,
    /// The byte the provider's record of this offer starts at: for agy,
    /// where the run's own part of the conversation's transcript starts (0
    /// for a fresh conversation); for Claude, the session transcript's
    /// length when the offer was handed off ([`Handoff::hand_off_from`]).
    pub from: u64,
    pub report: String,
    pub state: OfferState,
}

/// The adapter's answer to the node, as the wire names it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Answer {
    Accepted {
        turn: String,
    },
    Pending,
    /// The offer's exact text never reached a model call and never will: it
    /// was withdrawn ([`OfferState::Withdrawn`]). It may have been written to
    /// the agent all the same (a hook offer cut off by a checkpoint).
    NotSubmitted,
    Held,
    /// A `deliver` declined before anything was prepared: its run's
    /// custody was fenced, and this call wrote nothing.
    RefusedBeforePrepare,
}

impl Answer {
    pub fn status(&self) -> &'static str {
        match self {
            Self::Accepted { .. } => "accepted",
            Self::Pending => "pending",
            Self::NotSubmitted => "not_submitted",
            Self::Held => "held",
            Self::RefusedBeforePrepare => "refused_before_prepare",
        }
    }
}

/// The exact text an offer is presented as: the report, then its delivery
/// id on a line of its own, so two equal reports never prove each other.
pub fn presented_text(delivery: Id, report: &str) -> String {
    format!(
        "{}\n\n{}\n",
        report.trim_end_matches('\n'),
        delivery_line(delivery)
    )
}

/// The line that ends an offer's presented text ([`presented_text`]): a
/// nonce no other delivery's text holds.
pub fn delivery_line(delivery: Id) -> String {
    format!("Orient delivery {delivery:x}")
}

/// How agy records a PreInvocation hook's injected system message: this,
/// the text, then the closing tag (agy 1.5.x on sky, run db3d2184's
/// conversation 4a9cc36d step 1, 5 Dec 2026).
pub const HOOK_HEAD: &str = "The following is a <SYSTEM_MESSAGE> not actually sent by the user. \
It is provided by the system as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\n\
The following system message was injected by a PreInvocation hook:\n";
const HOOK_TAIL: &str = "</SYSTEM_MESSAGE>";
/// How agy records a stream-json user event: this, the text, then the
/// closing tag and an optional metadata block (step 63, same conversation).
pub const INPUT_HEAD: &str = "<USER_REQUEST>\n";
const INPUT_TAIL: &str = "</USER_REQUEST>";
const METADATA_HEAD: &str = "\n<ADDITIONAL_METADATA>";
const METADATA_TAIL: &str = "</ADDITIONAL_METADATA>";

/// Whether a transcript step is the trusted ingress of exactly `text`: the
/// hook's system message or the feeder's user event, each holding `text`
/// whole and nothing else. A tool's output quoting it is neither.
fn ingress_of(step: &serde_json::Value, text: &str) -> bool {
    if step
        .get("truncated_fields")
        .is_some_and(|fields| fields.as_array().is_none_or(|fields| !fields.is_empty()))
    {
        return false;
    }
    let Some(content) = step["content"].as_str() else {
        return false;
    };
    let text = text.trim_end_matches('\n');
    let only_newlines = |rest: &str| rest.bytes().all(|byte| byte == b'\n');
    match (step["source"].as_str(), step["type"].as_str()) {
        (Some("SYSTEM_SDK"), Some("SYSTEM_MESSAGE")) => content
            .strip_prefix(HOOK_HEAD)
            .and_then(|rest| rest.strip_prefix(text))
            .and_then(|rest| rest.strip_suffix(HOOK_TAIL))
            .is_some_and(only_newlines),
        (Some("USER_EXPLICIT"), Some("USER_INPUT")) => {
            let Some(rest) = content
                .strip_prefix(INPUT_HEAD)
                .and_then(|rest| rest.strip_prefix(text))
            else {
                return false;
            };
            let newlines = rest.len() - rest.trim_start_matches('\n').len();
            let Some(after) = rest[newlines..].strip_prefix(INPUT_TAIL) else {
                return false;
            };
            after.is_empty()
                || after
                    .strip_prefix(METADATA_HEAD)
                    .is_some_and(|meta| meta.trim_end().ends_with(METADATA_TAIL))
        }
        _ => false,
    }
}

fn step_index(step: &serde_json::Value) -> Option<u64> {
    match &step["step_index"] {
        serde_json::Value::String(text) => text.trim().parse().ok(),
        other => other.as_u64(),
    }
}

/// Agy can append a completed task notification to the same input after
/// the PreInvocation hook.
fn task_message(step: &serde_json::Value) -> bool {
    step["source"] == "SYSTEM"
        && step["type"] == "SYSTEM_MESSAGE"
        && step["status"] == "DONE"
        && step["content"]
            .as_str()
            .and_then(|content| content.split_once("<SYSTEM_MESSAGE>\n"))
            .is_some_and(|(_, body)| {
                body.starts_with("[Message] timestamp=") && body.ends_with(HOOK_TAIL)
            })
}

/// A capacity retry can leave a completed API error between the input
/// and the model call that consumes it. It is not presentation evidence
/// on its own. Require the provider's retry shape, not an arbitrary error.
fn capacity_retry(step: &serde_json::Value) -> bool {
    step["source"] == "SYSTEM"
        && step["type"] == "ERROR_MESSAGE"
        && step["status"] == "DONE"
        // Older transcripts give the status only in the transport error.
        && step.get("error_code").is_none_or(|code| code == 503)
        && step["error"].as_str().is_some_and(|error| {
            error
                .strip_prefix("API error (attempt ")
                .and_then(|s| s.split_once("): "))
                .is_some_and(|(attempt, detail)| {
                    attempt.parse::<u32>().is_ok_and(|n| n > 0)
                        && detail.starts_with("transport error (Unavailable, HTTP 503):")
                })
        })
}

/// Return the exact ingress step whose contiguous input reached a model
/// call with recorded input tokens. Gaps and other steps break the chain.
pub fn presented_step(transcript: &str, text: &str) -> Option<u64> {
    let mut steps: Vec<(u64, serde_json::Value)> = transcript
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|step| Some((step_index(&step)?, step)))
        .collect();
    steps.sort_by_key(|(index, _)| *index);
    let mut ingress = None;
    for pair in steps.windows(2) {
        let ((index, step), (next_index, next)) = (&pair[0], &pair[1]);
        if ingress_of(step, text) {
            ingress = Some(*index);
        }
        if ingress.is_none() || index.checked_add(1) != Some(*next_index) {
            ingress = None;
            continue;
        }
        if next["source"] == "MODEL"
            && next["type"] == "PLANNER_RESPONSE"
            && next["input_tokens"].as_u64().is_some()
        {
            return ingress;
        }
        if !task_message(next) && !capacity_retry(next) {
            ingress = None;
        }
    }
    None
}

/// What a provider's own record shows of an offer handed off to it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Evidence {
    /// The offer's exact text reached a model call, at this turn.
    Presented(String),
    /// agy only: the hook injected the offer's exact text, once, and agy's
    /// very next step was a completed CHECKPOINT: its provider summarised the
    /// conversation and the context ended before any model call read the
    /// text ([`interrupted_step`]). The summary paraphrases what came before
    /// it. This case requires a unique delivery line, so this is not a
    /// presentation; nor does it say the summary kept nothing of the text.
    Interrupted,
    /// Nothing either way, or nothing that can be trusted.
    Nothing,
}

impl From<Option<String>> for Evidence {
    fn from(turn: Option<String>) -> Self {
        turn.map_or(Self::Nothing, Self::Presented)
    }
}

/// Return the unique completed hook ingress when a completed checkpoint ends
/// its input before a planner call. Agy may append completed task notifications
/// to the same input. Every intervening index must exist exactly once and
/// contain one of those notifications. A repeated delivery line or an
/// incomplete transcript leaves the delivery unresolved.
pub fn interrupted_step(transcript: &str, text: &str, nonce: &str) -> Option<u64> {
    if transcript.matches(nonce).count() != 1 {
        return None;
    }
    let mut steps = Vec::new();
    for line in transcript.lines().filter(|line| !line.trim().is_empty()) {
        let step: serde_json::Value = serde_json::from_str(line).ok()?;
        steps.push((step_index(&step)?, step));
    }
    let hooked = |step: &serde_json::Value| {
        step["source"] == "SYSTEM_SDK" && step["status"] == "DONE" && ingress_of(step, text)
    };
    let mut ingress = steps.iter().filter(|(_, step)| hooked(step));
    let (index, _) = ingress.next()?;
    if ingress.next().is_some() {
        return None;
    }
    if steps.iter().filter(|(at, _)| at == index).count() != 1 {
        return None;
    }
    let mut at = *index;
    loop {
        at = at.checked_add(1)?;
        let mut matching = steps.iter().filter(|(i, _)| *i == at);
        let (_, step) = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        if task_message(step)
            && step
                .get("truncated_fields")
                .is_none_or(|fields| fields.as_array().is_some_and(|fields| fields.is_empty()))
        {
            continue;
        }
        return (step["source"] == "SYSTEM"
            && step["type"] == "CHECKPOINT"
            && step["status"] == "DONE")
            .then_some(*index);
    }
}

// Limit observed in agy PreInvocation records. Reserve 1 KiB for the
// provider envelope and the delivery line when selecting the hook path.
const HOOK_LIMIT: usize = 48 * 1024;
const HOOK_REPORT_LIMIT: usize = HOOK_LIMIT - 1024;

/// Agy records the clipped hook itself, including how many bytes it
/// omitted. Only the exact provider envelope and byte accounting identify
/// this failure. A missing nonce alone is never evidence of truncation.
fn clipped_hook(offer: &Offer, whole: &str) -> bool {
    let Some(part) = usize::try_from(offer.from)
        .ok()
        .and_then(|n| whole.get(n..))
    else {
        return false;
    };
    if part.contains(&delivery_line(offer.delivery)) {
        return false;
    }
    let text = presented_text(offer.delivery, &offer.report);
    let wrapped = format!("{HOOK_HEAD}{text}\n{HOOK_TAIL}");
    let Some(prefix) = wrapped.get(..HOOK_LIMIT) else {
        return false;
    };
    if prefix.len() == wrapped.len() {
        return false;
    }
    let expected = format!(
        "{prefix}\n<truncated {} bytes>\n\nNOTE: The output was truncated because it was too long. \
         Use a more targeted query or a smaller range to get the information you need.",
        wrapped.len() - prefix.len()
    );
    let mut found = false;
    for line in part.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(step) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        if step["source"] == "SYSTEM_SDK"
            && step["type"] == "SYSTEM_MESSAGE"
            && step["content"].as_str() == Some(expected.as_str())
        {
            if found
                || step["status"] != "DONE"
                || step_index(&step).is_none()
                || step.get("truncated_fields").is_some()
            {
                return false;
            }
            found = true;
        }
    }
    found
}

/// One zooid's sidecar.
pub struct Handoff {
    lock: PathBuf,
    file: PathBuf,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Sidecar {
    /// The run in custody: the only run whose producers hand anything off.
    /// Set when its producer starts ([`Handoff::open`]), cleared when its
    /// custody is fenced or it finishes ([`Handoff::close`]).
    live: Option<Id>,
    /// Where the run in custody's part of its conversation's transcript
    /// starts (0 for a fresh conversation, or with no run in custody).
    from: u64,
    /// The run the idle flag is for, and whether it is idle.
    idle: Option<(Id, bool)>,
    offer: Option<Offer>,
    /// The runs whose custody was fenced ([`Handoff::close`]), newest last:
    /// none of them takes custody again ([`Handoff::open`]). At most
    /// [`FENCED_KEPT`].
    fenced: Vec<Id>,
}

/// How many fenced runs the sidecar keeps. A zooid's contexts follow one
/// another, so only its latest runs can still have a producer running.
pub const FENCED_KEPT: usize = 64;

/// What reading the sidecar found: a record, none, or one that cannot be
/// trusted (unreadable, malformed), which answers `held`.
enum Read {
    Found(Sidecar),
    Untrusted,
}

fn hex(id: Id) -> String {
    format!("{id:x}")
}

fn encode(sidecar: &Sidecar) -> serde_json::Value {
    let offer = sidecar.offer.as_ref().map(|offer| {
        let (state, path, turn) = match &offer.state {
            OfferState::Prepared => ("prepared", None, None),
            OfferState::Handing(path) => ("handing", Some(path.label()), None),
            OfferState::Handled => ("handled", None, None),
            OfferState::Withdrawn => ("withdrawn", None, None),
            OfferState::Accepted(turn) => ("accepted", None, Some(turn.as_str())),
        };
        serde_json::json!({
            "delivery": hex(offer.delivery),
            "binding": hex(offer.binding),
            "run": hex(offer.run),
            "conversation": offer.conversation,
            "from": offer.from,
            "report": offer.report,
            "state": state,
            "path": path,
            "turn": turn,
        })
    });
    serde_json::json!({
        "live": sidecar.live.map(hex),
        "from": sidecar.from,
        "idle": sidecar.idle.map(|(run, idle)| serde_json::json!({ "run": hex(run), "idle": idle })),
        "offer": offer,
        "fenced": sidecar.fenced.iter().copied().map(hex).collect::<Vec<_>>(),
    })
}

fn decode(value: &serde_json::Value) -> Option<Sidecar> {
    let id = |value: &serde_json::Value, key: &str| value[key].as_str().and_then(Id::from_hex);
    let live = match &value["live"] {
        serde_json::Value::Null => None,
        live => Some(Id::from_hex(live.as_str()?)?),
    };
    let idle = match &value["idle"] {
        serde_json::Value::Null => None,
        idle => Some((id(idle, "run")?, idle["idle"].as_bool()?)),
    };
    let offer = match &value["offer"] {
        serde_json::Value::Null => None,
        offer => Some(Offer {
            delivery: id(offer, "delivery")?,
            binding: id(offer, "binding")?,
            run: id(offer, "run")?,
            conversation: offer["conversation"].as_str()?.to_owned(),
            from: offer["from"].as_u64()?,
            report: offer["report"].as_str()?.to_owned(),
            state: match offer["state"].as_str()? {
                "prepared" => OfferState::Prepared,
                "handing" => OfferState::Handing(Path::parse(offer["path"].as_str()?)?),
                "withdrawn" => OfferState::Withdrawn,
                "handled" => OfferState::Handled,
                "accepted" => OfferState::Accepted(offer["turn"].as_str()?.to_owned()),
                _ => return None,
            },
        }),
    };
    let from = match live {
        Some(_) => value["from"].as_u64()?,
        None => 0,
    };
    // A sidecar written before runs were fenced has none.
    let fenced = match &value["fenced"] {
        serde_json::Value::Null => Vec::new(),
        fenced => fenced
            .as_array()?
            .iter()
            .map(|run| Id::from_hex(run.as_str()?))
            .collect::<Option<Vec<_>>>()?,
    };
    Some(Sidecar {
        live,
        from,
        idle,
        offer,
        fenced,
    })
}

/// Why a claimed stdin hand-off write did not complete.
#[derive(Debug)]
pub(crate) enum StdinWriteError {
    /// Zero bytes entered the agent's stdin sink before it refused with
    /// `BrokenPipe` (either an already-closed OS pipe or a hosted input
    /// fenced before writing). Definitive proof of non-submission.
    NotSubmitted(anyhow::Error),
    /// One or more bytes may have entered the agent's stdin sink, or flush
    /// failed, or a non-`BrokenPipe` error occurred. The offer stays
    /// `Handing` until independent evidence resolves it.
    Ambiguous(anyhow::Error),
}

impl StdinWriteError {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::NotSubmitted(error) | Self::Ambiguous(error) => error,
        }
    }
}

impl Handoff {
    /// The sidecar of zooid `name` in Spawn's state directory.
    pub fn new(state_dir: &FsPath, name: &str) -> Self {
        Self {
            lock: state_dir.join(format!("{name}.offer.lock")),
            file: state_dir.join(format!("{name}.offer.json")),
        }
    }

    fn locked<T>(&self, change: impl FnOnce(&mut Read) -> Result<(T, bool)>) -> Result<T> {
        if let Some(dir) = self.lock.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock)
            .with_context(|| format!("open {}", self.lock.display()))?;
        lock.lock()
            .with_context(|| format!("lock {}", self.lock.display()))?;
        let mut read = match std::fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .ok()
                .and_then(|value| decode(&value))
                .map_or(Read::Untrusted, Read::Found),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Read::Found(Sidecar::default())
            }
            Err(_) => Read::Untrusted,
        };
        let (value, write) = change(&mut read)?;
        if write {
            let Read::Found(sidecar) = &read else {
                bail!("an untrusted offer sidecar is never rewritten");
            };
            self.write(sidecar)?;
        }
        Ok(value)
    }

    /// Write the sidecar, synced, as one rename.
    fn write(&self, sidecar: &Sidecar) -> Result<()> {
        let tmp = self.file.with_extension("json.tmp");
        {
            let mut file =
                std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
            file.write_all(&serde_json::to_vec(&encode(sidecar))?)
                .and_then(|()| file.sync_all())
                .with_context(|| format!("write {}", tmp.display()))?;
        }
        std::fs::rename(&tmp, &self.file)
            .with_context(|| format!("rename to {}", self.file.display()))?;
        if let Some(dir) = self.file.parent() {
            std::fs::File::open(dir)
                .and_then(|dir| dir.sync_all())
                .with_context(|| format!("sync {}", dir.display()))?;
        }
        Ok(())
    }

    /// The node's `deliver`, in this order:
    ///
    /// 1. A sidecar that cannot be read answers held and writes nothing.
    /// 2. The same delivery for the same binding again answers as it stands
    ///    ([`standing`]), whether or not its run is in custody: a repeat
    ///    changes nothing. An offer prepared while its run was in custody and
    ///    repeated after the fence is answered here, not refused.
    /// 3. A new delivery for a run whose custody was fenced ([`Handoff::close`])
    ///    answers [`Answer::RefusedBeforePrepare`] and writes nothing, even
    ///    while another run's offer is unresolved (that offer is untouched).
    ///    A fenced run never takes custody again, so nothing this call did can
    ///    ever be handed off. That is all the refusal proves: the sidecar holds
    ///    one offer and no history of deliveries, so a delivery handed off
    ///    earlier and since replaced in the slot is refused the same way. Only
    ///    the node can know a refusal is a delivery's first dispatch.
    ///    The sidecar keeps the newest [`FENCED_KEPT`] fenced runs; a run
    ///    pushed out of that window is not known to be fenced and goes on to 4.
    /// 4. Another delivery while one is unresolved (prepared or handing)
    ///    answers held and writes nothing.
    /// 5. Otherwise `offer` is written as prepared and answers pending,
    ///    whether its run is in custody or yet to take it (it gets its
    ///    offset then). Nobody hands off an offer of a run out of custody.
    pub fn deliver(&self, offer: Offer) -> Result<Answer> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                return Ok((Answer::Held, false));
            };
            if let Some(existing) = &sidecar.offer {
                if existing.delivery == offer.delivery && existing.binding == offer.binding {
                    return Ok((standing(existing), false));
                }
            }
            if sidecar.fenced.contains(&offer.run) {
                return Ok((Answer::RefusedBeforePrepare, false));
            }
            if sidecar.offer.as_ref().is_some_and(|existing| {
                matches!(
                    existing.state,
                    OfferState::Prepared | OfferState::Handing(_)
                )
            }) {
                return Ok((Answer::Held, false));
            }
            let from = if sidecar.live == Some(offer.run) {
                sidecar.from
            } else {
                0
            };
            sidecar.offer = Some(Offer {
                from,
                state: OfferState::Prepared,
                ..offer
            });
            Ok((Answer::Pending, true))
        })
    }

    /// A producer of `run` hands the prepared offer to the provider by
    /// `path`: the intent is written and synced first, then `write` gets the
    /// presented text. Only an offer of the producer's own run that is still
    /// prepared is handed off, and by stdin only while that run's agent is
    /// idle. The hook's call also marks the run as no longer idle (a model
    /// call is about to run), whether or not it hands anything off. Answers
    /// whether `write` ran; its error leaves the offer handing (ambiguous).
    pub fn hand_off(
        &self,
        run: Id,
        path: Path,
        write: impl FnOnce(&str) -> Result<()>,
    ) -> Result<bool> {
        self.hand_off_recording(run, path, None, true, |text| {
            write(text).map_err(StdinWriteError::Ambiguous)
        })
    }

    /// [`Self::hand_off`] by stdin for a feeder whose sink distinguishes a
    /// proven zero-byte refusal ([`StdinWriteError::NotSubmitted`]) from an
    /// ambiguous write failure ([`StdinWriteError::Ambiguous`]).
    pub(crate) fn hand_off_stdin(
        &self,
        run: Id,
        write: impl FnOnce(&str) -> std::result::Result<(), StdinWriteError>,
    ) -> Result<bool> {
        self.hand_off_recording(run, Path::Stdin, None, true, write)
    }

    /// [`Self::hand_off`] by stdin for an agent whose record of the offer
    /// starts at `from`, which the offer keeps: a fed Claude's session
    /// transcript, read just before the write, so whatever the write brings
    /// is after it. Claude has no Stop hook: its feeder stamps it idle
    /// ([`Self::stopped`]) from its report's turns.
    pub fn hand_off_from(
        &self,
        run: Id,
        from: u64,
        write: impl FnOnce(&str) -> Result<()>,
    ) -> Result<bool> {
        self.hand_off_recording(run, Path::Stdin, Some(from), true, |text| {
            write(text).map_err(StdinWriteError::Ambiguous)
        })
    }

    /// [`Self::hand_off_from`] with definitive zero-byte non-submission
    /// handling ([`StdinWriteError::NotSubmitted`]).
    pub(crate) fn hand_off_stdin_from(
        &self,
        run: Id,
        from: u64,
        write: impl FnOnce(&str) -> std::result::Result<(), StdinWriteError>,
    ) -> Result<bool> {
        self.hand_off_recording(run, Path::Stdin, Some(from), true, write)
    }

    /// Codex and Claude can consume an input during their active turn: Codex
    /// steers it into the turn, and Claude's CLI gives it to the model once
    /// the running tool ends, as a `queued_command` attachment
    /// ([`super::claude_feed::taken_in`]). This uses the same durable Handing
    /// intent without claiming that the turn is idle, with definitive
    /// zero-byte non-submission handling ([`StdinWriteError::NotSubmitted`]).
    pub(crate) fn steer_stdin_from(
        &self,
        run: Id,
        from: u64,
        write: impl FnOnce(&str) -> std::result::Result<(), StdinWriteError>,
    ) -> Result<bool> {
        self.hand_off_recording(run, Path::Stdin, Some(from), false, write)
    }

    /// Only the feeder that received an explicit stale-turn rejection may
    /// call this, after that exact turn completed. Ambiguous writes never
    /// return to Prepared. Recheck evidence under the sidecar lock, since
    /// a concurrent node lookup may already have accepted the offer.
    pub(crate) fn retry_rejected(
        &self,
        run: Id,
        delivery: Id,
        evidence: impl FnOnce(&Offer) -> Result<Option<String>>,
    ) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                bail!("unreadable sidecar");
            };
            if sidecar.live != Some(run) {
                return Ok(((), false));
            }
            let Some(offer) = sidecar.offer.as_mut() else {
                return Ok(((), false));
            };
            if offer.run != run
                || offer.delivery != delivery
                || offer.state != OfferState::Handing(Path::Stdin)
            {
                return Ok(((), false));
            }
            offer.state = match evidence(offer)? {
                Some(turn) => OfferState::Accepted(turn),
                None => OfferState::Prepared,
            };
            Ok(((), true))
        })
    }

    fn hand_off_recording(
        &self,
        run: Id,
        path: Path,
        from: Option<u64>,
        require_idle: bool,
        write: impl FnOnce(&str) -> std::result::Result<(), StdinWriteError>,
    ) -> Result<bool> {
        let handed = self.locked(|read| {
            let Read::Found(sidecar) = read else {
                return Ok((None, false));
            };
            // A late invocation must not overwrite the next run's idle state.
            if sidecar.live != Some(run) {
                return Ok((None, false));
            }
            let mut changed = false;
            if path == Path::Hook && sidecar.idle != Some((run, false)) {
                sidecar.idle = Some((run, false));
                changed = true;
            }
            let idle = sidecar.idle == Some((run, true));
            let Some(offer) = sidecar.offer.as_mut() else {
                return Ok((None, changed));
            };
            if offer.run != run
                || offer.state != OfferState::Prepared
                || (path == Path::Stdin && require_idle && !idle)
            {
                return Ok((None, changed));
            }
            // The hook can truncate a whole input at 48 KiB. Leave an
            // indivisible larger event prepared for the idle stdin feeder.
            if path == Path::Hook && offer.report.len() > HOOK_REPORT_LIMIT {
                return Ok((None, changed));
            }
            offer.state = OfferState::Handing(path);
            if let Some(from) = from {
                offer.from = from;
            }
            let text = presented_text(offer.delivery, &offer.report);
            Ok((Some((offer.binding, offer.delivery, text)), true))
        })?;
        let Some((binding, delivery, text)) = handed else {
            return Ok(false);
        };
        match write(&text) {
            Ok(()) => Ok(true),
            Err(error @ StdinWriteError::Ambiguous(_)) => Err(error.into_error()),
            Err(StdinWriteError::NotSubmitted(error)) => {
                if path == Path::Stdin {
                    if let Err(withdraw_error) =
                        self.withdraw_unwritten_stdin(run, binding, delivery)
                    {
                        return Err(anyhow::anyhow!(
                            "{error:#}; withdrawing the unwritten offer also failed: {withdraw_error:#}"
                        ));
                    }
                }
                Err(error)
            }
        }
    }

    /// Atomically fence `run` (without disturbing a successor already in
    /// custody) and withdraw the exact `Handing(Path::Stdin)` offer whose
    /// write failed before a single byte entered the pipe.
    fn withdraw_unwritten_stdin(&self, run: Id, binding: Id, delivery: Id) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                bail!("the offer sidecar cannot be read; unwritten offer was not withdrawn");
            };
            let mut changed = false;
            if !sidecar.fenced.contains(&run) {
                sidecar.fenced.push(run);
                let excess = sidecar.fenced.len().saturating_sub(FENCED_KEPT);
                sidecar.fenced.drain(..excess);
                changed = true;
            }
            if sidecar.live == Some(run) {
                sidecar.live = None;
                sidecar.from = 0;
                changed = true;
            }
            if let Some(offer) = sidecar.offer.as_mut() {
                if offer.run == run
                    && offer.binding == binding
                    && offer.delivery == delivery
                    && offer.state == OfferState::Handing(Path::Stdin)
                {
                    offer.state = OfferState::Withdrawn;
                    changed = true;
                }
            }
            Ok(((), changed))
        })
    }

    /// `run` takes custody: its producers may hand off from now on, and no
    /// other run's may; `from` is where its part of the conversation's
    /// transcript starts, which every offer for it is judged from. Its
    /// starting producer calls this once.
    pub fn open(&self, run: Id, from: u64) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                bail!("the offer sidecar cannot be read; nothing takes custody");
            };
            if sidecar.fenced.contains(&run) {
                bail!("run {run:x}'s custody was fenced; it takes none again");
            }
            sidecar.live = Some(run);
            sidecar.from = from;
            if let Some(offer) = sidecar.offer.as_mut() {
                if offer.run == run && offer.state == OfferState::Prepared {
                    offer.from = from;
                }
            }
            Ok(((), true))
        })
    }

    /// Before the successor binds, leave an explicitly clipped hook for
    /// re-offer. Older adapters understand Withdrawn, but cannot distinguish
    /// this provider record from an ambiguous handoff. No receipt is made.
    pub(super) fn recover_clipped_hook(&self, successor: Id, home: &FsPath) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                return Ok(((), false));
            };
            let Some(offer) = sidecar.offer.as_mut() else {
                return Ok(((), false));
            };
            if sidecar.live != Some(successor)
                || successor == offer.run
                || offer.report.len() <= HOOK_REPORT_LIMIT
                || !sidecar.fenced.contains(&offer.run)
                || offer.state != OfferState::Handing(Path::Hook)
            {
                return Ok(((), false));
            }
            let path = super::agy::transcript(home, &offer.conversation)?;
            if !clipped_hook(offer, &std::fs::read_to_string(path)?) {
                return Ok(((), false));
            }
            offer.state = OfferState::Withdrawn;
            Ok(((), true))
        })
    }

    /// `run`'s custody ends (fenced by its parent, or finished): none of its
    /// producers hands anything off afterwards, even an offer of its own run
    /// still prepared, and none takes custody again, whether or not it
    /// ever held it. Another run's custody is left alone.
    pub fn close(&self, run: Id) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                return Ok(((), false));
            };
            let mut changed = false;
            if !sidecar.fenced.contains(&run) {
                sidecar.fenced.push(run);
                let excess = sidecar.fenced.len().saturating_sub(FENCED_KEPT);
                sidecar.fenced.drain(..excess);
                changed = true;
            }
            if sidecar.live == Some(run) {
                sidecar.live = None;
                sidecar.from = 0;
                changed = true;
            }
            Ok(((), changed))
        })
    }

    /// Save a reaped run's verdict before its successor can change providers.
    /// A later run's report or a different conversation cannot settle this slot.
    fn finish_stdin(
        &self,
        run: Id,
        verdict: impl FnOnce(&Offer) -> Option<OfferState>,
    ) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                return Ok(((), false));
            };
            let Some(offer) = sidecar.offer.as_mut() else {
                return Ok(((), false));
            };
            if offer.run != run
                || !sidecar.fenced.contains(&run)
                || offer.state != OfferState::Handing(Path::Stdin)
            {
                return Ok(((), false));
            }
            let Some(state) = verdict(offer) else {
                return Ok(((), false));
            };
            offer.state = state;
            Ok(((), true))
        })
    }

    pub(super) fn finish_claude(&self, run: Id, projects: &FsPath, session: &str) -> Result<()> {
        use super::claude_feed::{self, Delivery};
        self.finish_stdin(run, |offer| {
            if offer.conversation != session {
                return None;
            }
            let path = claude_feed::session_file(projects, session)?;
            match claude_feed::scan(&path, offer.from, &delivery_line(offer.delivery), false) {
                Ok(Some(Delivery::Answered(at))) => {
                    Some(OfferState::Accepted(format!("{session}:{at}")))
                }
                Ok(Some(Delivery::QuotaRefused)) => Some(OfferState::Withdrawn),
                _ => None,
            }
        })
    }

    pub(super) fn finish_codex(&self, run: Id, state_dir: &FsPath, zooid: &str) -> Result<()> {
        use super::codex_feed::{self, Delivery};
        self.finish_stdin(run, |offer| {
            let path = codex_feed::rollout_file(state_dir, zooid, run, &offer.conversation)?;
            match codex_feed::scan(&path, offer.from, &delivery_line(offer.delivery)) {
                Ok(Some(Delivery::Answered(at))) => {
                    Some(OfferState::Accepted(format!("{}:{at}", offer.conversation)))
                }
                Ok(Some(Delivery::QuotaRefused)) => Some(OfferState::Withdrawn),
                _ => None,
            }
        })
    }

    /// Agy records the input even when quota or the context hook refuses
    /// the very next call. The hook also appends its error to the transcript.
    /// Require both the terminal refusal and the exact, unique final ingress.
    /// A later step, including a retry, leaves recovery to ordinary evidence.
    pub(super) fn finish_agy(&self, run: Id, home: &FsPath, report: &FsPath) -> Result<()> {
        use super::agy;
        self.finish_stdin(run, |offer| {
            let bytes = std::fs::read(report).ok()?;
            let last = bytes.trim_ascii_end().rsplit(|&b| b == b'\n').next()?;
            let result = agy::agy_result(last)?;
            if result.conversation_id.as_deref() != Some(&offer.conversation)
                || result.status.as_deref() != Some("ERROR")
                || !result.response.as_deref().unwrap_or_default().is_empty()
            {
                return None;
            }
            let error = result.error.as_deref()?;
            let hook = error.starts_with(agy::CONTEXT_LIMIT_MARKER) && agy::ended_by_limit(&result);
            if !hook && !error.starts_with("Individual quota reached.") {
                return None;
            }
            let path = agy::transcript(home, &offer.conversation).ok()?;
            let whole = std::fs::read_to_string(path).ok()?;
            let part = agy::own_part(&whole, offer.from);
            let mut lines = part.lines().rev();
            let mut last: serde_json::Value = serde_json::from_str(lines.next()?).ok()?;
            if hook {
                // Only the matching terminal SDK refusal immediately after
                // this input rules out a model call. Never cross a missing step.
                if last["source"] != "SYSTEM_SDK"
                    || last["type"] != "ERROR_MESSAGE"
                    || last["status"] != "DONE"
                    || last["error"] != error
                {
                    return None;
                }
                let refused = step_index(&last)?;
                last = serde_json::from_str(lines.next()?).ok()?;
                if step_index(&last)?.checked_add(1)? != refused {
                    return None;
                }
            }
            let index = step_index(&last)?;
            if last["source"] != "USER_EXPLICIT"
                || last["status"] != "DONE"
                || !ingress_of(&last, &presented_text(offer.delivery, &offer.report))
            {
                return None;
            }
            let nonce = delivery_line(offer.delivery);
            for line in lines {
                let step: serde_json::Value = serde_json::from_str(line).ok()?;
                if step_index(&step)? >= index
                    || step["content"].as_str().is_some_and(|s| s.contains(&nonce))
                {
                    return None;
                }
            }
            Some(OfferState::Withdrawn)
        })
    }

    /// The Stop hook of `run`: agy's loop ended; `fully_idle` when every
    /// background task is done too. Only then may the feeder write.
    pub fn stopped(&self, run: Id, fully_idle: bool) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                return Ok(((), false));
            };
            if sidecar.fenced.contains(&run) {
                return Ok(((), false));
            }
            let changed = sidecar.idle != Some((run, fully_idle));
            sidecar.idle = Some((run, fully_idle));
            Ok(((), changed))
        })
    }

    /// The node's `lookup` of `delivery` for `binding`, for agy.
    /// `transcript` reads the offer's conversation's whole
    /// `transcript_full.jsonl`; only the run's own part (from the offer's
    /// `from`) is judged ([`agy_evidence`]). `predecessor` is the node's
    /// lookup for the binding its current grant replaced.
    pub fn lookup(
        &self,
        binding: Id,
        delivery: Id,
        predecessor: bool,
        transcript: impl FnOnce(&Offer) -> Result<String>,
    ) -> Result<Answer> {
        self.lookup_by(binding, delivery, predecessor, |offer| {
            Ok(agy_evidence(offer, &transcript(offer)?))
        })
    }

    /// The node's `lookup`, judged by `evidence`: what the provider's own
    /// record shows of a handed-off offer ([`Evidence`]). An error is no
    /// evidence. In this order:
    ///
    /// 1. A presentation is accepted, whatever else the record shows.
    /// 2. A hook offer the record shows cut off by a checkpoint
    ///    ([`Evidence::Interrupted`]) is withdrawn and answers
    ///    `not_submitted`, only on the predecessor's lookup and only once its
    ///    run is fenced ([`Handoff::close`]) and not in custody: no producer
    ///    of it runs again, and its record is final. `not_submitted` then
    ///    means the exact text never reached a model call, although the hook
    ///    wrote it; the node offers it again, which may repeat it.
    /// 3. A prepared offer is withdrawn on the predecessor's lookup once its
    ///    run is out of custody.
    /// 4. Anything else is held on the predecessor's lookup, and pending on
    ///    the live binding's.
    pub fn lookup_by(
        &self,
        binding: Id,
        delivery: Id,
        predecessor: bool,
        evidence: impl FnOnce(&Offer) -> Result<Evidence>,
    ) -> Result<Answer> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                return Ok((Answer::Held, false));
            };
            let live = sidecar.live;
            let fenced = sidecar
                .offer
                .as_ref()
                .is_some_and(|offer| sidecar.fenced.contains(&offer.run));
            let Some(offer) = sidecar.offer.as_mut() else {
                return Ok((Answer::Held, false));
            };
            if offer.delivery != delivery || offer.binding != binding {
                return Ok((Answer::Held, false));
            }
            match &offer.state {
                OfferState::Accepted(turn) => {
                    return Ok((Answer::Accepted { turn: turn.clone() }, false))
                }
                OfferState::Withdrawn => return Ok((Answer::NotSubmitted, false)),
                OfferState::Handled => return Ok((Answer::Held, false)),
                OfferState::Prepared | OfferState::Handing(_) => {}
            }
            let mut interrupted = false;
            if matches!(offer.state, OfferState::Handing(_)) {
                match evidence(offer) {
                    Ok(Evidence::Presented(turn)) => {
                        offer.state = OfferState::Accepted(turn.clone());
                        return Ok((Answer::Accepted { turn }, true));
                    }
                    Ok(Evidence::Interrupted) => interrupted = true,
                    Ok(Evidence::Nothing) | Err(_) => {}
                }
            }
            Ok(match (&offer.state, predecessor) {
                // The hook wrote it, and the provider summarised the
                // conversation before any model call read it. Only for a
                // fenced run out of custody: its record can grow no more.
                (OfferState::Handing(Path::Hook), true)
                    if interrupted && fenced && live != Some(offer.run) =>
                {
                    offer.state = OfferState::Withdrawn;
                    (Answer::NotSubmitted, true)
                }
                // Only once its run's custody is fenced: until then a
                // producer of that run may still hand it off.
                (OfferState::Prepared, true) if live != Some(offer.run) => {
                    offer.state = OfferState::Withdrawn;
                    (Answer::NotSubmitted, true)
                }
                (_, true) => (Answer::Held, false),
                (_, false) => (Answer::Pending, false),
            })
        })
    }

    /// `read`, run while `run` holds custody and the sidecar is locked: no
    /// other run takes custody meanwhile, and `run`'s is not fenced (its
    /// parent's [`Self::close`] waits). `None` when `run` does not hold it.
    /// A parent publishes what depends on the run's custody in `read`, so it
    /// is published before the run's fence or not at all. The lock is held
    /// while `read` runs: keep it short, and take inside it no lock whose
    /// holder may wait for this one.
    pub fn while_in_custody<T>(&self, run: Id, read: impl FnOnce() -> T) -> Result<Option<T>> {
        self.locked(|sidecar| match sidecar {
            Read::Found(sidecar) if sidecar.live == Some(run) => Ok((Some(read()), false)),
            Read::Found(_) => Ok((None, false)),
            Read::Untrusted => bail!("the offer sidecar cannot be read"),
        })
    }

    /// The run in custody, if any; `Err` when the sidecar cannot be read.
    pub fn custody(&self) -> Result<Option<Id>> {
        self.locked(|read| match read {
            Read::Found(sidecar) => Ok((sidecar.live, false)),
            Read::Untrusted => bail!("the offer sidecar cannot be read"),
        })
    }

    /// A hosted hook can outlive its owner closing the feed. A fenced
    /// invocation still belongs to the sidecar, never the standalone inbox.
    pub(super) fn uses_sidecar(&self, run: Id) -> Result<bool> {
        self.locked(|read| match read {
            Read::Found(sidecar) => Ok((
                sidecar.live == Some(run) || sidecar.fenced.contains(&run),
                false,
            )),
            Read::Untrusted => bail!("the offer sidecar cannot be read"),
        })
    }

    /// The PreInvocation hook's injection for `run` in custody, in the
    /// shape [`super::agy::hook_answer`] reads from an inbox: the prepared
    /// offer handed off by [`Path::Hook`] as additional context. `None`
    /// when nothing is handed off. Called only for a model call that
    /// proceeds, never for one the hook ends.
    pub fn injection(&self, run: Id) -> Result<Option<serde_json::Value>> {
        let mut text = None;
        self.hand_off(run, Path::Hook, |presented| {
            text = Some(presented.to_owned());
            Ok(())
        })?;
        Ok(text
            .map(|text| serde_json::json!({ "hookSpecificOutput": { "additionalContext": text } })))
    }

    /// The hook command is inherited by child conversations. Check the
    /// parent's init even between offers, since Invocation and Stop both
    /// change idle state. Neither a missing id nor a partial init proves it.
    fn agy_parent(&self, run: Id, conversation: Option<&str>, report: &FsPath) -> Result<bool> {
        let Some(id) = conversation else {
            return Ok(false);
        };
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                bail!("unreadable sidecar")
            };
            if sidecar.fenced.contains(&run)
                || sidecar.live.is_some_and(|live| live != run)
                || sidecar
                    .offer
                    .as_ref()
                    .is_some_and(|o| o.run == run && o.conversation != id)
            {
                return Ok((false, false));
            }
            // The first Stop can race open(): the initial prompt goes out
            // before the feeder takes custody. The run's init is already
            // present then. The mutators recheck fencing under their lock.
            Ok((super::operations::agy_parent_matches(report, id), false))
        })
    }

    pub(super) fn agy_injection(
        &self,
        run: Id,
        conversation: Option<&str>,
        report: &FsPath,
    ) -> Result<Option<serde_json::Value>> {
        if !self.agy_parent(run, conversation, report)? {
            return Ok(None);
        }
        self.injection(run)
    }

    pub(super) fn agy_stopped(
        &self,
        run: Id,
        conversation: Option<&str>,
        report: &FsPath,
        fully_idle: bool,
    ) -> Result<()> {
        if self.agy_parent(run, conversation, report)? {
            self.stopped(run, fully_idle)?;
        }
        Ok(())
    }

    /// Called by the owner after proving all messages independently read.
    /// Keep a retryable marker if the ledger write is interrupted. Lookup
    /// still answers Held because the provider outcome remains unknown.
    pub fn finish_read_messages(
        &self,
        successor: Id,
        binding: Id,
        delivery: Id,
        run: Id,
        conversation: &str,
        report: &str,
    ) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                bail!("missing handoff")
            };
            let offer = sidecar
                .offer
                .as_mut()
                .context("missing predecessor offer")?;
            if successor == run
                || sidecar.live != Some(successor)
                || !sidecar.fenced.contains(&run)
                || offer.run != run
                || offer.binding != binding
                || offer.delivery != delivery
                || offer.conversation != conversation
                || offer.report != report
            {
                bail!("handoff does not match the fenced predecessor and its successor");
            }
            match offer.state {
                OfferState::Handled => Ok(((), false)),
                OfferState::Handing(_) => {
                    offer.state = OfferState::Handled;
                    Ok(((), true))
                }
                _ => bail!("predecessor offer is not an uncertain handoff"),
            }
        })
    }

    /// Explicit operator reconciliation for a fenced `Prepared` offer whose
    /// original run holds no custody (`live.is_none()`). Refuses any live
    /// custody, unfenced run, handed-off/accepted/handled offer, or tuple
    /// mismatch. Idempotent on `OfferState::Withdrawn` so an interrupted
    /// ledger write retries cleanly.
    pub fn withdraw_fenced_prepared(
        &self,
        binding: Id,
        delivery: Id,
        run: Id,
        conversation: &str,
        report: &str,
    ) -> Result<()> {
        self.locked(|read| {
            let Read::Found(sidecar) = read else {
                bail!("missing handoff")
            };
            let offer = sidecar.offer.as_mut().context("missing prepared offer")?;
            if sidecar.live.is_some() {
                bail!("handoff still has live custody; cannot reconcile prepared offer");
            }
            if !sidecar.fenced.contains(&run) {
                bail!("offer run is not fenced; cannot reconcile prepared offer");
            }
            if offer.run != run
                || offer.binding != binding
                || offer.delivery != delivery
                || offer.conversation != conversation
                || offer.report != report
            {
                bail!("handoff offer does not match the original binding tuple");
            }
            match offer.state {
                OfferState::Withdrawn => Ok(((), false)),
                OfferState::Prepared => {
                    offer.state = OfferState::Withdrawn;
                    Ok(((), true))
                }
                OfferState::Handing(_) | OfferState::Accepted(_) | OfferState::Handled => {
                    bail!("handoff offer is not a prepared offer; cannot withdraw")
                }
            }
        })
    }

    /// The offer as it stands, for inspection; `Err` when the sidecar
    /// cannot be trusted.
    pub fn offer(&self) -> Result<Option<Offer>> {
        self.locked(|read| match read {
            Read::Found(sidecar) => Ok((sidecar.offer.clone(), false)),
            Read::Untrusted => bail!("the offer sidecar cannot be read"),
        })
    }
}

/// Agy can copy the latest user request verbatim into a checkpoint and
/// present that checkpoint to the next call. Only accept that exact chain
/// on stdin. A quote in the generated summary or the delivery ID alone
/// proves nothing. The turn still names the original user input.
fn carried_stdin_step(
    transcript: &str,
    text: &str,
    nonce: &str,
    source: Option<(&FsPath, &str)>,
) -> Option<u64> {
    let occurrences = transcript.matches(nonce).count();
    if occurrences != 2 && !(occurrences == 1 && source.is_some()) {
        return None;
    }
    let mut steps = std::collections::BTreeMap::new();
    for line in transcript.lines().filter(|l| !l.trim().is_empty()) {
        let step: serde_json::Value = serde_json::from_str(line).ok()?;
        if steps.insert(step_index(&step)?, step).is_some() {
            return None;
        }
    }
    let (&index, _) = steps.iter().find(|(_, s)| {
        s["source"] == "USER_EXPLICIT" && s["status"] == "DONE" && ingress_of(s, text)
    })?;
    let checkpoint = steps.get(&index.checked_add(1)?)?;
    let model = steps.get(&index.checked_add(2)?)?;
    if checkpoint["source"] != "SYSTEM"
        || checkpoint["type"] != "CHECKPOINT"
        || checkpoint["status"] != "DONE"
        || checkpoint
            .get("truncated_fields")
            .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()))
        || model["source"] != "MODEL"
        || model["type"] != "PLANNER_RESPONSE"
        || model["status"] != "DONE"
        || model["input_tokens"].as_u64()? == 0
    {
        return None;
    }
    let content = checkpoint["content"]
        .as_str()?
        .strip_prefix("# Resuming from a compaction\n")?;
    if occurrences == 1 {
        let (home, conversation) = source?;
        carry::verified(home, conversation, index, content, text, nonce)?;
        return Some(index);
    }
    let (before_summary, _) = content.split_once("\n<summary>")?;
    let (_, requests) = before_summary.split_once("\n# User Requests\n")?;
    let prefix = requests
        .trim_end_matches('\n')
        .strip_suffix(text.trim_end_matches('\n'))?;
    let number = prefix.lines().last()?.strip_suffix(". ")?;
    (!number.is_empty() && number.bytes().all(|c| c.is_ascii_digit())).then_some(index)
}

/// agy's evidence, from the run's own part of the conversation's `whole`
/// transcript (from the offer's `from`): the step at which the offer's exact
/// text was presented directly or carried verbatim into a model call by a
/// checkpoint, as `<conversation>:<step>`; else
/// whether its hook ingress was cut off by a checkpoint
/// ([`interrupted_step`]); else nothing.
pub fn agy_evidence(offer: &Offer, whole: &str) -> Evidence {
    agy_evidence_in(offer, whole, None)
}

fn agy_evidence_in(offer: &Offer, whole: &str, home: Option<&FsPath>) -> Evidence {
    let part = usize::try_from(offer.from)
        .ok()
        .and_then(|from| whole.get(from..))
        .unwrap_or("");
    let text = presented_text(offer.delivery, &offer.report);
    let presented = presented_step(part, &text).or_else(|| {
        if offer.state == OfferState::Handing(Path::Stdin) {
            carried_stdin_step(
                part,
                &text,
                &delivery_line(offer.delivery),
                home.map(|h| (h, offer.conversation.as_str())),
            )
        } else {
            None
        }
    });
    if let Some(step) = presented {
        return Evidence::Presented(format!("{}:{step}", offer.conversation));
    }
    match interrupted_step(part, &text, &delivery_line(offer.delivery)) {
        Some(_) => Evidence::Interrupted,
        None => Evidence::Nothing,
    }
}

/// Claude's evidence: in the session's transcript among `projects` (the
/// offer's conversation is the session), from the offer's `from` (its length
/// at hand-off), a line that presented the offer's delivery line and then an
/// answer ([`super::claude_feed::presented_at`]), as `<session>:<byte>`.
pub fn claude_turn(projects: &FsPath, offer: &Offer) -> Result<Option<String>> {
    let Some(path) = super::claude_feed::session_file(projects, &offer.conversation) else {
        return Ok(None);
    };
    Ok(
        super::claude_feed::presented_at(&path, offer.from, &delivery_line(offer.delivery))?
            .map(|at| format!("{}:{at}", offer.conversation)),
    )
}

/// What a repeated `deliver` answers for the offer already there.
fn standing(offer: &Offer) -> Answer {
    match &offer.state {
        OfferState::Accepted(turn) => Answer::Accepted { turn: turn.clone() },
        OfferState::Withdrawn | OfferState::Handled => Answer::Held,
        OfferState::Prepared | OfferState::Handing(_) => Answer::Pending,
    }
}

/// The private file in a node delivery profile's directory naming the
/// recipient this adapter serves, written by the trusted bind.
pub const RECIPIENT_FILE: &str = "spawn-recipient.json";

/// Whom a node delivery profile delivers to: the zooid, the Spawn state
/// directory its sidecar lives in, and where its agent's transcripts are.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Recipient {
    pub zooid: String,
    pub state_dir: PathBuf,
    pub transcripts: Transcripts,
}

/// The fed agent a recipient is, and where its own record of its turns is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Transcripts {
    /// agy: the zooid's agy home (`"agy_home"`). A recipient file that names
    /// no provider is agy's, as every one was before Claude was fed.
    Agy { home: PathBuf },
    /// Claude: its `~/.claude/projects` (`"claude_projects"`); the node's
    /// conversation is the run's session.
    Claude { projects: PathBuf },
    /// Per-run CODEX_HOME derives from the recipient and the offer run.
    Codex,
}

impl Recipient {
    /// The provider's own record, read for `offer` ([`agy_evidence`],
    /// [`claude_turn`], [`codex_turn`]). Only agy's can show an offer cut
    /// off by a checkpoint.
    fn evidence(&self, offer: &Offer) -> Result<Evidence> {
        match &self.transcripts {
            Transcripts::Agy { home } => {
                let path = super::agy::transcript(home, &offer.conversation)?;
                let whole = std::fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                Ok(agy_evidence_in(offer, &whole, Some(home)))
            }
            Transcripts::Claude { projects } => claude_turn(projects, offer).map(Evidence::from),
            Transcripts::Codex => {
                codex_turn(&self.state_dir, &self.zooid, offer).map(Evidence::from)
            }
        }
    }
}

impl Recipient {
    /// [`RECIPIENT_FILE`] in `data_dir`: both private to this user (the
    /// directory and the file give nothing to group or others), the file a
    /// regular file, every path absolute, the zooid a plain name.
    pub fn load(data_dir: &FsPath) -> Result<Self> {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        let private = |path: &FsPath, dir: bool| -> Result<()> {
            let meta = std::fs::symlink_metadata(path)
                .with_context(|| format!("inspect {}", path.display()))?;
            let kind = if dir { meta.is_dir() } else { meta.is_file() };
            if !kind || meta.uid() != me || meta.mode() & 0o077 != 0 {
                bail!("{} is not private to this user", path.display());
            }
            Ok(())
        };
        if !data_dir.is_absolute() {
            bail!("the delivery profile directory must be absolute");
        }
        private(data_dir, true)?;
        let file = data_dir.join(RECIPIENT_FILE);
        private(&file, false)?;
        let bytes = std::fs::read(&file).with_context(|| format!("read {}", file.display()))?;
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).with_context(|| format!("parse {}", file.display()))?;
        let object = value
            .as_object()
            .context("the recipient is not an object")?;
        let provider = match object.get("provider") {
            None => "agy",
            Some(value) => value
                .as_str()
                .context("the recipient's provider is not a name")?,
        };
        let locator = match provider {
            "agy" => Some("agy_home"),
            "claude" => Some("claude_projects"),
            "codex" => None,
            other => bail!("the recipient's provider {other:?} is not fed"),
        };
        if let Some(key) = object.keys().find(|key| {
            !matches!(key.as_str(), "zooid" | "state_dir" | "provider")
                && Some(key.as_str()) != locator
        }) {
            bail!("the recipient names a field {key:?} its {provider} provider does not carry");
        }
        let text = |key: &str| -> Result<&str> {
            object
                .get(key)
                .and_then(|value| value.as_str())
                .with_context(|| format!("the recipient has no {key}"))
        };
        let zooid = text("zooid")?;
        if !super::agy::plain_id(zooid) {
            bail!("the recipient's zooid {zooid:?} is not a plain name");
        }
        let path = |key: &str| -> Result<PathBuf> {
            let path = PathBuf::from(text(key)?);
            if !path.is_absolute() {
                bail!("the recipient's {key} must be absolute");
            }
            Ok(path)
        };
        Ok(Self {
            zooid: zooid.to_owned(),
            state_dir: path("state_dir")?,
            transcripts: match provider {
                "agy" => Transcripts::Agy {
                    home: path("agy_home")?,
                },
                "claude" => Transcripts::Claude {
                    projects: path("claude_projects")?,
                },
                _ => Transcripts::Codex,
            },
        })
    }
}

/// Independent Codex evidence, addressed by the run as well as the thread.
pub(crate) fn codex_turn(state_dir: &FsPath, zooid: &str, offer: &Offer) -> Result<Option<String>> {
    let Some(path) =
        super::codex_feed::rollout_file(state_dir, zooid, offer.run, &offer.conversation)
    else {
        return Ok(None);
    };
    Ok(
        super::codex_feed::presented_at(&path, offer.from, &delivery_line(offer.delivery))?
            .map(|at| format!("{}:{at}", offer.conversation)),
    )
}

/// The node's two calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Call {
    Deliver,
    Lookup,
}

/// The adapter's whole answer to one call of the node: `request` is the
/// node's JSON, the answer `{delivery, binding, status, turn}`. A request
/// that is not exactly the wire's shape is an error (the node then keeps
/// the claim held), never an answer.
pub fn answer(recipient: &Recipient, call: Call, request: &[u8]) -> Result<serde_json::Value> {
    let value: serde_json::Value =
        serde_json::from_slice(request).context("the request is not JSON")?;
    let object = value.as_object().context("the request is not an object")?;
    for key in object.keys() {
        let known = match key.as_str() {
            "delivery" | "binding" | "workspace" | "persona" | "run" | "conversation" => true,
            "report" => call == Call::Deliver,
            "predecessor" => call == Call::Lookup,
            _ => false,
        };
        if !known {
            bail!("the request names {key:?}, which a {call:?} does not carry");
        }
    }
    let id = |key: &str| -> Result<Id> {
        object
            .get(key)
            .and_then(|value| value.as_str())
            .and_then(Id::from_hex)
            .with_context(|| format!("the request's {key} is not an id"))
    };
    let delivery = id("delivery")?;
    let binding = id("binding")?;
    id("workspace")?;
    id("persona")?;
    let run = id("run")?;
    let conversation = object
        .get("conversation")
        .and_then(|value| value.as_str())
        .filter(|conversation| super::agy::plain_id(conversation))
        .context("the request's conversation is not a plain name")?;
    let handoff = Handoff::new(&recipient.state_dir, &recipient.zooid);
    let answer = match call {
        Call::Deliver => {
            let report = object
                .get("report")
                .and_then(|value| value.as_str())
                .filter(|report| !report.is_empty())
                .context("a delivery carries its report")?;
            handoff.deliver(Offer {
                delivery,
                binding,
                run,
                conversation: conversation.to_owned(),
                from: 0,
                report: report.to_owned(),
                state: OfferState::Prepared,
            })?
        }
        Call::Lookup => {
            let predecessor = match object.get("predecessor") {
                None => false,
                Some(value) => value.as_bool().context("predecessor is not a boolean")?,
            };
            handoff.lookup_by(binding, delivery, predecessor, |offer| {
                recipient.evidence(offer)
            })?
        }
    };
    let turn = match &answer {
        Answer::Accepted { turn } => Some(turn.as_str()),
        _ => None,
    };
    Ok(serde_json::json!({
        "delivery": hex(delivery),
        "binding": hex(binding),
        "status": answer.status(),
        "turn": turn,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::prelude::*;

    fn step(index: u64, source: &str, kind: &str, content: &str) -> String {
        serde_json::json!({
            "step_index": index, "source": source, "type": kind, "status": "DONE",
            "content": content,
        })
        .to_string()
    }

    fn model(index: u64) -> String {
        serde_json::json!({
            "step_index": index, "source": "MODEL", "type": "PLANNER_RESPONSE",
            "status": "DONE", "input_tokens": 18923, "cache_read_tokens": 0,
        })
        .to_string()
    }

    fn hook_step(index: u64, text: &str) -> String {
        step(
            index,
            "SYSTEM_SDK",
            "SYSTEM_MESSAGE",
            &format!(
                "{HOOK_HEAD}{}\n\n</SYSTEM_MESSAGE>",
                text.trim_end_matches('\n')
            ),
        )
    }

    fn input_step(index: u64, text: &str) -> String {
        step(
            index,
            "USER_EXPLICIT",
            "USER_INPUT",
            &format!(
                "{INPUT_HEAD}{}\n\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local \
                 time is: 2026-12-05T15:19:41+01:00.\n</ADDITIONAL_METADATA>",
                text.trim_end_matches('\n')
            ),
        )
    }

    fn lines(lines: &[String]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    #[test]
    fn a_completed_capacity_retry_keeps_the_input_until_the_recorded_call() {
        let text = presented_text(*ufoid(), "News: hello");
        let input = input_step(555, &text);
        let retry = |i| {
            serde_json::json!({
                "step_index": i, "source":"SYSTEM", "type":"ERROR_MESSAGE", "status":"DONE",
                "error_code":503, "error":"API error (attempt 1): transport error (Unavailable, HTTP 503): No capacity available"
            })
        };
        let check = |tail: &[String]| presented_step(&format!("{input}\n{}", lines(tail)), &text);
        let error = retry(556).to_string();
        assert_eq!(check(&[error.clone(), model(557)]), Some(555));
        assert_eq!(
            check(&[error.clone(), retry(557).to_string(), model(558)]),
            Some(555)
        );
        let mut legacy = retry(556);
        legacy.as_object_mut().unwrap().remove("error_code");
        let hook = hook_step(555, &text);
        assert_eq!(
            presented_step(&lines(&[hook, legacy.to_string(), model(557)]), &text),
            Some(555)
        );
        assert_eq!(check(&[error.clone()]), None);
        assert_eq!(check(&[error.clone(), model(558)]), None);
        assert_eq!(
            check(&[error, step(557, "MODEL", "PLANNER_RESPONSE", "")]),
            None
        );
        for (field, value) in [
            ("status", serde_json::json!("ACTIVE")),
            ("source", serde_json::json!("MODEL")),
            ("error_code", serde_json::json!(400)),
            ("error", serde_json::json!("request cancelled")),
            (
                "error",
                serde_json::json!("API error (attempt 1): INVALID_ARGUMENT: input too long"),
            ),
            (
                "error",
                serde_json::json!(
                    "API error (attempt x): transport error (Unavailable, HTTP 503): no capacity"
                ),
            ),
        ] {
            let mut other = retry(556);
            other[field] = value;
            assert_eq!(check(&[other.to_string(), model(557)]), None);
        }
    }

    // c61b6dd9, steps 154–156: a scheduled task woke agy in the same
    // model input as the hook. The evidence still names the hook step.
    #[test]
    fn scheduled_message_shares_the_call_with_the_hook() {
        let text = presented_text(*ufoid(), "News: hello");
        let hook = hook_step(154, &text);
        let body = "<SYSTEM_MESSAGE>\n[Message] timestamp=t sender=c/task-152 \
                    priority=HIGH content=ready\n</SYSTEM_MESSAGE>";
        let message = |index| step(index, "SYSTEM", "SYSTEM_MESSAGE", body);
        let check = |tail: &[String]| presented_step(&format!("{hook}\n{}", lines(tail)), &text);
        assert_eq!(check(&[message(155), model(156)]), Some(154));
        assert_eq!(check(&[message(155), message(156), model(157)]), Some(154));
        assert_eq!(check(&[message(155)]), None);
        assert_eq!(check(&[message(155), model(157)]), None);
        assert_eq!(check(&[message(156), model(157)]), None);
        assert_eq!(
            check(&[step(155, "MODEL", "SYSTEM_MESSAGE", body), model(156)]),
            None
        );
        assert_eq!(
            check(&[step(155, "SYSTEM", "ERROR_MESSAGE", body), model(156)]),
            None
        );
        assert_eq!(
            check(&[
                message(155),
                step(156, "MODEL", "GENERIC", "tool"),
                model(157)
            ]),
            None
        );
        assert_eq!(
            check(&[message(155), step(156, "MODEL", "PLANNER_RESPONSE", "")]),
            None
        );
    }

    /// The shapes are agy's own (conversation 4a9cc36d, steps 1-2 and
    /// 63-64): the hook's system message or the feeder's user event, each
    /// with the model's call as the very next step.
    #[test]
    fn only_a_whole_trusted_ingress_right_before_a_model_call_is_presented() {
        let delivery = *ufoid();
        let text = presented_text(delivery, "News: Discord #general, JP 14:02.\n");
        assert!(text.ends_with(&format!("Orient delivery {delivery:x}\n")));
        assert_eq!(
            presented_step(&lines(&[model(0), hook_step(1, &text), model(2)]), &text),
            Some(1)
        );
        assert_eq!(
            presented_step(
                &lines(&[model(62), input_step(63, &text), model(64)]),
                &text
            ),
            Some(63)
        );
        // Recorded but no model call yet, or something else came first.
        assert_eq!(presented_step(&lines(&[hook_step(1, &text)]), &text), None);
        assert_eq!(
            presented_step(
                &lines(&[
                    hook_step(1, &text),
                    step(2, "SYSTEM", "SYSTEM_MESSAGE", "x"),
                    model(3)
                ]),
                &text
            ),
            None
        );
        // A tool's output quoting it whole is not its ingress.
        assert_eq!(
            presented_step(
                &lines(&[
                    step(
                        1,
                        "MODEL",
                        "GENERIC",
                        &format!("{HOOK_HEAD}{text}</SYSTEM_MESSAGE>")
                    ),
                    model(2)
                ]),
                &text
            ),
            None
        );
        // Part of it, more than it, or another delivery's is not it.
        let other = presented_text(*ufoid(), "News: Discord #general, JP 14:02.\n");
        assert_eq!(
            presented_step(&lines(&[hook_step(1, &other), model(2)]), &text),
            None
        );
        assert_eq!(
            presented_step(
                &lines(&[hook_step(1, &format!("{text}and more")), model(2)]),
                &text
            ),
            None
        );
        // A truncated record proves nothing.
        let mut truncated: serde_json::Value = serde_json::from_str(&hook_step(1, &text)).unwrap();
        truncated["truncated_fields"] = serde_json::json!(["content"]);
        assert_eq!(
            presented_step(&lines(&[truncated.to_string(), model(2)]), &text),
            None
        );
    }

    struct Case {
        _dir: tempfile::TempDir,
        handoff: Handoff,
        offer: Offer,
    }

    fn case(from: u64) -> Case {
        let dir = tempfile::tempdir().unwrap();
        let handoff = Handoff::new(dir.path(), "zooid");
        let offer = Offer {
            delivery: *ufoid(),
            binding: *ufoid(),
            run: *ufoid(),
            conversation: "4a9cc36d".to_owned(),
            from,
            report: "News: one line.\n".to_owned(),
            state: OfferState::Prepared,
        };
        Case {
            _dir: dir,
            handoff,
            offer,
        }
    }

    fn hand(case: &Case, run: Id, path: Path) -> Option<String> {
        let mut written = None;
        let ran = case
            .handoff
            .hand_off(run, path, |text| {
                written = Some(text.to_owned());
                Ok(())
            })
            .unwrap();
        assert_eq!(ran, written.is_some());
        written
    }

    #[test]
    fn agy_child_cannot_take_parent_news_or_change_idle_between_offers() {
        let c = case(0);
        let run = c.offer.run;
        let parent = Some(c.offer.conversation.as_str());
        let child = Some("child");
        let report = c._dir.path().join("zooid.report");
        let h = &c.handoff;
        h.open(run, 0).unwrap();
        let invoke = |id| h.agy_injection(run, id, &report).unwrap();
        let stop = |id, idle| h.agy_stopped(run, id, &report, idle).unwrap();
        let init = format!(
            r#"{{"event":"init","conversation_id":"{}"}}"#,
            parent.unwrap()
        );
        std::fs::write(&report, format!("{init}\n")).unwrap();
        stop(parent, true);
        assert!(invoke(child).is_none());
        stop(child, false);
        h.deliver(c.offer.clone()).unwrap();
        assert!(invoke(None).is_none());
        assert!(invoke(child).is_none());
        assert_eq!(h.offer().unwrap().unwrap().state, OfferState::Prepared);
        assert!(hand(&c, run, Path::Stdin).is_some());

        let c = case(0);
        let run = c.offer.run;
        let h = &c.handoff;
        h.open(run, 0).unwrap();
        h.deliver(c.offer.clone()).unwrap();
        h.agy_stopped(run, child, &report, true).unwrap();
        assert!(hand(&c, run, Path::Stdin).is_none());
        std::fs::write(&report, &init).unwrap();
        assert!(h.agy_injection(run, parent, &report).unwrap().is_none());
        std::fs::write(&report, format!("{init}\n")).unwrap();
        assert!(h.agy_injection(run, parent, &report).unwrap().is_some());
        h.close(run).unwrap();
        assert!(h.agy_injection(run, parent, &report).unwrap().is_none());
    }

    #[test]
    fn agy_child_stop_before_open_does_not_make_stdin_ready() {
        for (conversation, expected) in [
            (None, false),
            (Some("child"), false),
            (Some("4a9cc36d"), true),
        ] {
            let c = case(0);
            let report = c._dir.path().join("zooid.report");
            let run = c.offer.run;
            std::fs::write(
                &report,
                concat!(
                    r#"{"event":"init","conversation_id":"4a9cc36d"}"#,
                    "\n",
                    r#"{"event":"init","conversation_id":"child"}"#,
                    "\n",
                ),
            )
            .unwrap();
            c.handoff
                .agy_stopped(run, conversation, &report, true)
                .unwrap();
            c.handoff.open(run, 0).unwrap();
            c.handoff.deliver(c.offer.clone()).unwrap();
            assert_eq!(hand(&c, run, Path::Stdin).is_some(), expected);
        }
    }

    #[test]
    fn agy_child_is_still_refused_when_the_offer_and_init_disagree() {
        let c = case(0);
        let run = c.offer.run;
        let report = c._dir.path().join("zooid.report");
        c.handoff.open(run, 0).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        std::fs::write(
            &report,
            concat!(r#"{"event":"init","conversation_id":"other"}"#, "\n"),
        )
        .unwrap();
        for conversation in [Some("other"), Some("4a9cc36d"), None] {
            assert!(c
                .handoff
                .agy_injection(run, conversation, &report)
                .unwrap()
                .is_none());
        }
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Prepared
        );
    }

    fn no_transcript(_: &Offer) -> Result<String> {
        panic!("nothing to judge")
    }

    #[test]
    fn deliver_prepares_one_offer_and_hands_it_off_once() {
        let c = case(0);
        let run = c.offer.run;
        // Its run not in custody (another's is): prepared all the same, and
        // handed off by nobody until its own run takes custody.
        c.handoff.open(*ufoid(), 0).unwrap();
        assert_eq!(c.handoff.deliver(c.offer.clone()).unwrap(), Answer::Pending);
        assert_eq!(hand(&c, run, Path::Hook), None);
        c.handoff.open(run, 0).unwrap();
        assert_eq!(c.handoff.deliver(c.offer.clone()).unwrap(), Answer::Pending);
        let other = Offer {
            delivery: *ufoid(),
            ..c.offer.clone()
        };
        assert_eq!(c.handoff.deliver(other).unwrap(), Answer::Held);
        // Stdin only while that run is idle.
        assert_eq!(hand(&c, run, Path::Stdin), None);
        c.handoff.stopped(run, false).unwrap();
        assert_eq!(hand(&c, run, Path::Stdin), None);
        c.handoff.stopped(*ufoid(), true).unwrap();
        assert_eq!(hand(&c, run, Path::Stdin), None);
        // Another run's producer never hands it off.
        assert_eq!(hand(&c, *ufoid(), Path::Hook), None);
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, false, no_transcript)
                .unwrap(),
            Answer::Pending
        );
        c.handoff.stopped(run, true).unwrap();
        let text = hand(&c, run, Path::Stdin).unwrap();
        assert_eq!(text, presented_text(c.offer.delivery, &c.offer.report));
        // Handed off once: neither path presents it again.
        c.handoff.stopped(run, true).unwrap();
        assert_eq!(hand(&c, run, Path::Stdin), None);
        assert_eq!(hand(&c, run, Path::Hook), None);
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Handing(Path::Stdin)
        );
    }

    #[test]
    fn the_hook_ends_idleness_and_a_failed_write_stays_handing() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.open(run, c.offer.from).unwrap();
        c.handoff.stopped(run, true).unwrap();
        // A model call about to run: the feeder may not write any more.
        assert_eq!(hand(&c, run, Path::Hook), None);
        c.handoff.deliver(c.offer.clone()).unwrap();
        assert_eq!(hand(&c, run, Path::Stdin), None);
        assert!(c
            .handoff
            .hand_off(run, Path::Hook, |_| bail!("stdout closed"))
            .is_err());
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Handing(Path::Hook)
        );
    }

    #[test]
    fn lookup_accepts_only_the_runs_own_record_of_its_presentation() {
        let earlier = lines(&[model(0)]);
        let c = case(earlier.len() as u64);
        let run = c.offer.run;
        c.handoff.open(run, c.offer.from).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        let text = hand(&c, run, Path::Hook).unwrap();
        let recorded = |whole: String| {
            move |offer: &Offer| {
                assert_eq!(offer.conversation, "4a9cc36d");
                Ok(whole.clone())
            }
        };
        // Recorded, but no model call has followed yet.
        assert_eq!(
            c.handoff
                .lookup(
                    c.offer.binding,
                    c.offer.delivery,
                    false,
                    recorded(format!("{earlier}{}", lines(&[hook_step(1, &text)])))
                )
                .unwrap(),
            Answer::Pending
        );
        let whole = format!("{earlier}{}", lines(&[hook_step(1, &text), model(2)]));
        let accepted = Answer::Accepted {
            turn: "4a9cc36d:1".to_owned(),
        };
        // Another binding's lookup learns nothing.
        assert_eq!(
            c.handoff
                .lookup(*ufoid(), c.offer.delivery, false, recorded(whole.clone()))
                .unwrap(),
            Answer::Held
        );
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, false, recorded(whole))
                .unwrap(),
            accepted
        );
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, no_transcript)
                .unwrap(),
            accepted
        );
    }

    /// A presentation recorded before the run's own part of a continued
    /// conversation is the earlier context's, not this run's.
    #[test]
    fn a_record_before_the_runs_part_is_not_its_presentation() {
        let c = case(0);
        let run = c.offer.run;
        let text = presented_text(c.offer.delivery, &c.offer.report);
        let whole = lines(&[hook_step(1, &text), model(2), model(3)]);
        let from = lines(&[hook_step(1, &text), model(2)]).len() as u64;
        // The run's part starts where its custody says, whatever the node
        // names: the adapter never opens the pile.
        c.handoff.open(run, from).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        assert_eq!(c.handoff.offer().unwrap().unwrap().from, from);
        assert_eq!(hand(&c, run, Path::Hook), Some(text));
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, false, |_| Ok(whole))
                .unwrap(),
            Answer::Pending
        );
    }

    #[test]
    fn a_predecessor_lookup_withdraws_only_a_fenced_prepared_offer() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.open(run, c.offer.from).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        // Still in custody: its producers may yet hand it off.
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, |_| Ok(
                    String::new()
                ))
                .unwrap(),
            Answer::Held
        );
        // The same run's old hook, after its custody is fenced and before any
        // successor offer exists, hands nothing off.
        c.handoff.close(run).unwrap();
        assert_eq!(hand(&c, run, Path::Hook), None);
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, |_| Ok(
                    String::new()
                ))
                .unwrap(),
            Answer::NotSubmitted
        );
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Withdrawn
        );
        // Fenced for good: the run takes no custody again, and nothing
        // hands the withdrawn offer off.
        assert!(c.handoff.open(run, c.offer.from).is_err());
        assert_eq!(c.handoff.custody().unwrap(), None);
        assert_eq!(hand(&c, run, Path::Hook), None);
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, no_transcript)
                .unwrap(),
            Answer::NotSubmitted
        );
        // The successor's offer replaces it.
        let next = Offer {
            delivery: *ufoid(),
            binding: *ufoid(),
            run: *ufoid(),
            ..c.offer.clone()
        };
        c.handoff.open(next.run, 0).unwrap();
        assert_eq!(c.handoff.deliver(next).unwrap(), Answer::Pending);
    }

    fn sidecar_bytes(case: &Case) -> Option<Vec<u8>> {
        std::fs::read(&case.handoff.file).ok()
    }

    /// An offer prepared while its run held custody, delivered again after
    /// the run was fenced, answers as it stands: the repeat changes nothing.
    #[test]
    fn a_repeat_after_the_fence_answers_as_it_stands() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        assert_eq!(c.handoff.deliver(c.offer.clone()).unwrap(), Answer::Pending);
        c.handoff.close(run).unwrap();
        let before = sidecar_bytes(&c);
        assert!(before.is_some());
        assert_eq!(c.handoff.deliver(c.offer.clone()).unwrap(), Answer::Pending);
        assert_eq!(sidecar_bytes(&c), before);
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Prepared
        );
    }

    /// A run neither in custody nor fenced may still take custody: its
    /// offer is prepared, as before.
    #[test]
    fn a_run_yet_to_take_custody_is_still_prepared() {
        let c = case(0);
        assert_eq!(sidecar_bytes(&c), None);
        assert_eq!(c.handoff.deliver(c.offer.clone()).unwrap(), Answer::Pending);
        assert!(sidecar_bytes(&c).is_some());
        let written = c.handoff.offer().unwrap().unwrap();
        assert_eq!(written.delivery, c.offer.delivery);
        assert_eq!(written.state, OfferState::Prepared);
    }

    /// A new delivery for a run whose custody was fenced is refused before
    /// anything is prepared: the sidecar is left byte for byte as it was.
    #[test]
    fn a_new_delivery_for_a_fenced_run_is_refused_and_writes_nothing() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        c.handoff.close(run).unwrap();
        let before = sidecar_bytes(&c);
        assert!(before.is_some());
        assert_eq!(
            c.handoff.deliver(c.offer.clone()).unwrap(),
            Answer::RefusedBeforePrepare
        );
        assert_eq!(sidecar_bytes(&c), before);
        assert_eq!(c.handoff.offer().unwrap(), None);
        // Fenced without ever holding custody: refused all the same.
        let never = case(0);
        never.handoff.close(never.offer.run).unwrap();
        let before = sidecar_bytes(&never);
        assert_eq!(
            never.handoff.deliver(never.offer.clone()).unwrap(),
            Answer::RefusedBeforePrepare
        );
        assert_eq!(sidecar_bytes(&never), before);
    }

    /// The refusal comes before the one-slot check: a fenced run's new
    /// delivery is refused, not held, and the other run's prepared offer
    /// stays exactly as it was.
    #[test]
    fn a_fenced_run_is_refused_even_while_another_offer_is_prepared() {
        let c = case(0);
        let other = Offer {
            delivery: *ufoid(),
            binding: *ufoid(),
            run: *ufoid(),
            ..c.offer.clone()
        };
        c.handoff.open(other.run, 0).unwrap();
        assert_eq!(c.handoff.deliver(other.clone()).unwrap(), Answer::Pending);
        c.handoff.close(c.offer.run).unwrap();
        let before = sidecar_bytes(&c);
        assert_eq!(
            c.handoff.deliver(c.offer.clone()).unwrap(),
            Answer::RefusedBeforePrepare
        );
        assert_eq!(sidecar_bytes(&c), before);
        let standing = c.handoff.offer().unwrap().unwrap();
        assert_eq!(standing.delivery, other.delivery);
        assert_eq!(standing.state, OfferState::Prepared);
    }

    /// A refusal proves only that this call wrote nothing. Here the same
    /// delivery was presented and accepted, then a successor's offer
    /// replaced the resolved slot: a late repeat of it is refused like a
    /// first attempt, though it was handed off. Telling the two apart is
    /// the node's to do; the successor's offer is untouched.
    #[test]
    fn a_replay_after_an_accepted_offer_was_replaced_is_refused_too() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        let text = hand(&c, run, Path::Hook).unwrap();
        let whole = lines(&[hook_step(1, &text), model(2)]);
        assert!(matches!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, false, |_| Ok(whole))
                .unwrap(),
            Answer::Accepted { .. }
        ));
        c.handoff.close(run).unwrap();
        let next = Offer {
            delivery: *ufoid(),
            binding: *ufoid(),
            run: *ufoid(),
            ..c.offer.clone()
        };
        c.handoff.open(next.run, 0).unwrap();
        assert_eq!(c.handoff.deliver(next.clone()).unwrap(), Answer::Pending);
        let before = sidecar_bytes(&c);
        assert_eq!(
            c.handoff.deliver(c.offer.clone()).unwrap(),
            Answer::RefusedBeforePrepare
        );
        assert_eq!(sidecar_bytes(&c), before);
        let standing = c.handoff.offer().unwrap().unwrap();
        assert_eq!(standing.delivery, next.delivery);
        assert_eq!(standing.state, OfferState::Prepared);
    }

    /// The sidecar keeps only the newest [`FENCED_KEPT`] fenced runs: a run
    /// pushed out of that window is not known to be fenced, and its
    /// delivery is prepared as for any run out of custody.
    #[test]
    fn a_run_beyond_the_fence_window_is_prepared_as_before() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.close(run).unwrap();
        for _ in 0..FENCED_KEPT {
            c.handoff.close(*ufoid()).unwrap();
        }
        assert_eq!(c.handoff.deliver(c.offer.clone()).unwrap(), Answer::Pending);
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Prepared
        );
        assert_eq!(hand(&c, run, Path::Hook), None);
    }

    /// Graceful rollover: the node may still deliver to a binding whose
    /// context is over. A new delivery for that fenced run is refused and
    /// nothing is written, so nothing is there for a lookup to find: it
    /// answers held, and the node's own record decides. (An offer prepared
    /// before the fence is withdrawn by the successor's predecessor lookup,
    /// as before.) An offer delivered before its run took custody is
    /// prepared, and judged from where that custody says its part starts.
    #[test]
    fn a_late_offer_is_refused_and_an_early_one_is_prepared() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        c.handoff.close(run).unwrap();
        assert_eq!(
            c.handoff.deliver(c.offer.clone()).unwrap(),
            Answer::RefusedBeforePrepare
        );
        assert_eq!(hand(&c, run, Path::Hook), None);
        assert_eq!(c.handoff.offer().unwrap(), None);
        for predecessor in [false, true] {
            assert_eq!(
                c.handoff
                    .lookup(
                        c.offer.binding,
                        c.offer.delivery,
                        predecessor,
                        no_transcript
                    )
                    .unwrap(),
                Answer::Held
            );
        }

        let early = case(0);
        let run = early.offer.run;
        assert_eq!(
            early.handoff.deliver(early.offer.clone()).unwrap(),
            Answer::Pending
        );
        early.handoff.open(run, 4096).unwrap();
        assert_eq!(early.handoff.offer().unwrap().unwrap().from, 4096);
        assert!(hand(&early, run, Path::Hook).is_some());
    }

    #[test]
    fn fenced_hooks_never_fall_back_to_the_pile_or_disturb_the_successor() {
        let c = case(0);
        let old = *ufoid();
        let next = c.offer.run;
        assert!(!c.handoff.uses_sidecar(old).unwrap());
        c.handoff.open(old, 0).unwrap();
        assert!(c.handoff.uses_sidecar(old).unwrap());
        c.handoff.close(old).unwrap();
        assert_eq!(c.handoff.custody().unwrap(), None);
        assert!(c.handoff.uses_sidecar(old).unwrap());
        assert_eq!(c.handoff.injection(old).unwrap(), None);
        c.handoff.open(next, 0).unwrap();
        c.handoff.stopped(next, true).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        assert!(c.handoff.uses_sidecar(old).unwrap());
        assert!(!c.handoff.uses_sidecar(*ufoid()).unwrap());
        assert_eq!(c.handoff.injection(old).unwrap(), None);
        c.handoff.stopped(old, false).unwrap();
        assert!(hand(&c, next, Path::Stdin).is_some());
    }

    /// The hook decides that the context is over before it hands anything
    /// off: a call it ends gets no news, and the offer stays prepared.
    #[test]
    fn the_hook_injects_only_into_a_call_that_proceeds() {
        use super::super::agy::{hook_answer, AgyHook, ContextFill};
        let c = case(0);
        let run = c.offer.run;
        // Not in custody: the hook leaves it to the old route.
        assert_eq!(c.handoff.custody().unwrap(), None);
        c.handoff.open(run, 0).unwrap();
        assert_eq!(c.handoff.custody().unwrap(), Some(run));
        c.handoff.deliver(c.offer.clone()).unwrap();
        let over = ContextFill {
            occupancy: 500_000,
            compacted: true,
            context_full: false,
        };
        let ended = hook_answer(AgyHook::Invocation, Some(&over), || {
            c.handoff.injection(run).unwrap()
        })
        .unwrap();
        assert_eq!(ended["terminationBehavior"], "terminate");
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Prepared
        );
        let proceeding = hook_answer(AgyHook::Invocation, None, || {
            c.handoff.injection(run).unwrap()
        })
        .unwrap();
        assert_eq!(
            proceeding["injectSteps"][0]["systemMessage"]["systemMessage"],
            presented_text(c.offer.delivery, &c.offer.report)
        );
        assert!(proceeding.get("terminationBehavior").is_none());
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Handing(Path::Hook)
        );
        // Once: the next call gets nothing.
        assert_eq!(
            hook_answer(AgyHook::Invocation, None, || c
                .handoff
                .injection(run)
                .unwrap()),
            None
        );
    }

    #[test]
    fn handed_off_without_record_missing_or_corrupt_stays_held() {
        let c = case(0);
        let run = c.offer.run;
        // Nothing there.
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, no_transcript)
                .unwrap(),
            Answer::Held
        );
        c.handoff.open(run, c.offer.from).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        hand(&c, run, Path::Hook).unwrap();
        c.handoff.close(run).unwrap();
        // Handed off, and the record cannot be read or shows nothing.
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, |_| bail!("gone"))
                .unwrap(),
            Answer::Held
        );
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, |_| Ok(
                    String::new()
                ))
                .unwrap(),
            Answer::Held
        );
        // A corrupt sidecar is held, never rewritten, never handed off.
        std::fs::write(&c.handoff.file, b"{\"offer\":").unwrap();
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, no_transcript)
                .unwrap(),
            Answer::Held
        );
        assert_eq!(c.handoff.deliver(c.offer.clone()).unwrap(), Answer::Held);
        assert!(c.handoff.open(run, 0).is_err());
        assert_eq!(hand(&c, run, Path::Hook), None);
        assert_eq!(std::fs::read(&c.handoff.file).unwrap(), b"{\"offer\":");
    }

    /// agy's record of a compaction: its provider summarised the
    /// conversation and the context ended. The summary is a paraphrase; it
    /// holds no offer's exact text or delivery line.
    fn checkpoint(index: u64) -> String {
        step(
            index,
            "SYSTEM",
            "CHECKPOINT",
            "# Resuming from a compaction\n\nA summary of the work so far.",
        )
    }

    /// A tool's output that quotes `text`: not an ingress, but a second
    /// place the offer's delivery line is in the record.
    fn quoting_step(index: u64, text: &str) -> String {
        step(index, "MODEL", "TOOL_RESULT", &format!("quoted: {text}"))
    }

    #[test]
    fn read_recovery_needs_the_fenced_offer_and_survives_an_interrupted_ledger_write() {
        let c = case(0);
        let old = &c.offer;
        let next = *ufoid();
        let finish = |successor, offer: &Offer| {
            c.handoff.finish_read_messages(
                successor,
                offer.binding,
                offer.delivery,
                offer.run,
                &offer.conversation,
                &offer.report,
            )
        };
        c.handoff.open(old.run, 0).unwrap();
        c.handoff.deliver(old.clone()).unwrap();
        hand(&c, old.run, Path::Hook).unwrap();
        assert!(finish(next, old).is_err());
        c.handoff.close(old.run).unwrap();
        c.handoff.open(next, 0).unwrap();
        assert!(finish(*ufoid(), old).is_err());
        for other in [
            Offer {
                delivery: *ufoid(),
                ..old.clone()
            },
            Offer {
                binding: *ufoid(),
                ..old.clone()
            },
            Offer {
                run: *ufoid(),
                ..old.clone()
            },
            Offer {
                conversation: "elsewhere".into(),
                ..old.clone()
            },
            Offer {
                report: "different".into(),
                ..old.clone()
            },
        ] {
            assert!(finish(next, &other).is_err());
        }
        let fresh = Offer {
            delivery: *ufoid(),
            binding: *ufoid(),
            run: next,
            ..old.clone()
        };
        assert_eq!(c.handoff.deliver(fresh.clone()).unwrap(), Answer::Held);
        finish(next, old).unwrap();
        assert_eq!(replaced_lookup(&c, String::new()), Answer::Held);
        finish(next, old).unwrap();
        assert_eq!(c.handoff.deliver(fresh).unwrap(), Answer::Pending);
        assert!(finish(next, old).is_err());
        assert!(hand(&c, next, Path::Hook).is_some());
    }

    /// `c`'s offer handed off by `path` in its run, that run then fenced and
    /// a successor in custody; returns the presented text.
    fn handed_then_replaced(c: &Case, path: Path) -> String {
        let run = c.offer.run;
        c.handoff.open(run, c.offer.from).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        if path == Path::Stdin {
            c.handoff.stopped(run, true).unwrap();
        }
        let text = hand(c, run, path).unwrap();
        c.handoff.close(run).unwrap();
        c.handoff.open(*ufoid(), 0).unwrap();
        text
    }

    /// The predecessor lookup of `c`'s offer, judged by `whole`.
    fn replaced_lookup(c: &Case, whole: String) -> Answer {
        c.handoff
            .lookup(c.offer.binding, c.offer.delivery, true, move |_| Ok(whole))
            .unwrap()
    }

    #[test]
    fn large_hook_waits_for_stdin_and_a_proven_old_clip_requeues_only_after_fencing() {
        let mut c = case(0);
        c.offer.report = "a".repeat(60_000);
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        assert_eq!(c.handoff.injection(run).unwrap(), None);
        assert!(hand(&c, run, Path::Stdin).is_none());
        c.handoff.stopped(run, true).unwrap();
        let text = hand(&c, run, Path::Stdin).unwrap();
        assert_eq!(text, presented_text(c.offer.delivery, &c.offer.report));
        let path = super::super::agy::transcript(c._dir.path(), &c.offer.conversation).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let full = format!("{HOOK_HEAD}{text}\n{HOOK_TAIL}");
        let bytes = full.len() - 49152;
        let clipped = format!("{}\n<truncated {bytes} bytes>\n\nNOTE: The output was truncated because it was too long. Use a more targeted query or a smaller range to get the information you need.", &full[..49152]);
        let record = step(7, "SYSTEM_SDK", "SYSTEM_MESSAGE", &clipped);
        let trace = lines(&[record.clone(), model(8)]);
        assert!(clipped_hook(&c.offer, &trace));
        assert!(!clipped_hook(
            &c.offer,
            &trace.replace("SYSTEM_SDK", "MODEL")
        ));
        assert!(!clipped_hook(
            &c.offer,
            &trace.replace("truncated ", "truncated 9")
        ));
        assert!(!clipped_hook(&c.offer, &format!("{trace}{record}")));
        assert!(!clipped_hook(
            &c.offer,
            &format!("{trace}{}", hook_step(9, &text))
        ));
        assert!(!clipped_hook(&c.offer, &format!("{trace}{{")));
        std::fs::write(&path, trace).unwrap();
        // Recreate a pre-fix sidecar, written by a hook rather than stdin.
        let recover = |id| c.handoff.recover_clipped_hook(id, c._dir.path()).unwrap();
        let next = *ufoid();
        c.handoff.close(run).unwrap();
        c.handoff.open(next, 0).unwrap();
        recover(next);
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Handing(Path::Stdin)
        );
        let mut old = c.offer.clone();
        old.state = OfferState::Handing(Path::Hook);
        let seed = |fenced| {
            let sidecar = Sidecar {
                live: Some(next),
                offer: Some(old.clone()),
                fenced,
                ..Default::default()
            };
            std::fs::write(&c.handoff.file, encode(&sidecar).to_string()).unwrap();
        };
        seed(vec![]);
        recover(next);
        assert_eq!(replaced_lookup(&c, String::new()), Answer::Held);
        seed(vec![run]);
        recover(*ufoid());
        assert_eq!(replaced_lookup(&c, String::new()), Answer::Held);
        recover(next);
        assert_eq!(replaced_lookup(&c, String::new()), Answer::NotSubmitted);
    }

    #[test]
    fn clipped_stdin_needs_the_original_last_request_and_next_planner() {
        let c = case(0);
        let text = handed_then_replaced(&c, Path::Stdin);
        let dir = c.handoff.lock.parent().unwrap();
        let (recipient, _) = recipient(dir);
        let home = dir.join("home");
        let file = super::super::agy::transcript(&home, &c.offer.conversation).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let input = input_step(1, &text);
        let mut shown = "# Resuming from a compaction\n\n# User Requests\nThe following were user requests from the truncated conversation in chronological order:\n1. ".to_owned();
        let earlier = "e".repeat(48 * 1024 - shown.len());
        shown.push_str(&earlier);
        shown.push_str("\n<truncated 1000 bytes>\n\nNOTE: The output was truncated because it was too long. Use a more targeted query or a smaller range to get the information you need.");
        let checkpoint = step(2, "SYSTEM", "CHECKPOINT", &shown);
        let earlier = earlier.as_str();
        let trace = |last| lines(&[input.clone(), checkpoint.clone(), last]);
        let lookup = || {
            answer(
                &recipient,
                Call::Lookup,
                &request(&c.offer, None, Some(true)),
            )
            .unwrap()
        };
        std::fs::write(&file, trace(model(3))).unwrap();
        assert_eq!(lookup()["status"], "held");
        let seed = |original, requests: &[&str], summary| {
            carry::fixture(&home, &c.offer.conversation, original, requests, summary)
        };
        for (original, requests, summary) in [
            ("different", vec![earlier, text.as_str()], "<summary>"),
            (&text, vec!["different", &text], "<summary>"),
            (&text, vec![earlier, &text, "later"], "<summary>"),
            (&text, vec![earlier, &text, &text], "<summary>"),
            (&text, vec![earlier], "<summary>"),
        ] {
            seed(original, &requests, summary);
            assert_eq!(lookup()["status"], "held");
        }
        let summary = format!("<summary>{text}");
        seed(&text, &[earlier, &text], &summary);
        assert_eq!(lookup()["status"], "held");
        seed(&text, &[earlier, &text], "<summary>ok");
        for invalid in [
            model(4),
            model(3).replace("18923", "0"),
            model(3).replace("DONE", "ERROR"),
        ] {
            std::fs::write(&file, trace(invalid)).unwrap();
            assert_eq!(lookup()["status"], "held");
        }
        std::fs::write(&file, trace(model(3))).unwrap();
        assert_eq!(lookup()["turn"], "4a9cc36d:1");
        assert_eq!(lookup()["status"], "accepted");
    }

    // Between turns, the provider can repeat the entire latest request in
    // the checkpoint's user-request list, before the generated summary.
    #[test]
    fn only_a_verbatim_stdin_carry_into_a_model_call_counts() {
        let c = case(0);
        let text = handed_then_replaced(&c, Path::Stdin);
        let input = input_step(1, &text);
        let carry = |body: &str| {
            let content = format!(
                "# Resuming from a compaction\n\n# User Requests\nEarlier requests\n\n\
                 80. {body}\n\n<summary>\nShortened context."
            );
            step(2, "SYSTEM", "CHECKPOINT", &content)
        };
        let checkpoint = carry(&text);
        let mut clipped: serde_json::Value = serde_json::from_str(&checkpoint).unwrap();
        clipped["truncated_fields"] = serde_json::json!(["content"]);
        for trace in [
            vec![input.clone(), step(2, "SYSTEM", "CHECKPOINT", &format!("# Resuming from a compaction\n\n# User Requests\n1. Earlier\n\n<summary>\n80. {text}")), model(3)],
            vec![input.clone(), checkpoint.clone(), model(3).replace("18923", "0")],
            vec![input.clone(), checkpoint.clone()],
            vec![input.clone(), checkpoint.clone(), model(4)],
            vec![input.clone(), clipped.to_string(), model(3)],
            vec![
                input.clone(),
                carry(&delivery_line(c.offer.delivery)),
                model(3),
            ],
            vec![input.clone(), carry(&format!("other {text}")), model(3)],
            vec![
                input.clone(),
                checkpoint.clone(),
                model(3),
                quoting_step(4, &text),
            ],
            vec![
                input.clone(),
                checkpoint.clone(),
                model(3),
                checkpoint.clone(),
            ],
            vec![input.clone(), checkpoint.clone(), model(3), model(3)],
        ] {
            assert_eq!(replaced_lookup(&c, lines(&trace)), Answer::Held);
        }
        let other = case(0);
        let hook = handed_then_replaced(&other, Path::Hook);
        assert_eq!(
            replaced_lookup(
                &other,
                lines(&[input_step(1, &hook), carry(&hook), model(3)])
            ),
            Answer::Held
        );
        assert_eq!(
            replaced_lookup(&c, lines(&[input, checkpoint, model(3)])),
            Answer::Accepted {
                turn: "4a9cc36d:1".to_owned()
            }
        );
    }

    /// The hook injected the offer, and agy's very next step was a completed
    /// CHECKPOINT: the context ended with no model call on the exact text.
    /// Pending while the run is live; once it is fenced and replaced, the
    /// predecessor lookup withdraws it (not_submitted), so the node offers it
    /// again: a repeat is allowed, a false settle is not.
    #[test]
    fn a_hook_offer_cut_off_by_a_checkpoint_is_withdrawn_once_its_run_is_fenced() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        let text = hand(&c, run, Path::Hook).unwrap();
        let whole = lines(&[model(0), hook_step(1, &text), checkpoint(2), model(3)]);
        let lookup = |predecessor: bool| {
            let whole = whole.clone();
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, predecessor, move |_| {
                    Ok(whole)
                })
                .unwrap()
        };
        let handing = OfferState::Handing(Path::Hook);
        // Live: still pending, and a predecessor lookup of a live run held.
        assert_eq!(lookup(false), Answer::Pending);
        assert_eq!(lookup(true), Answer::Held);
        assert_eq!(c.handoff.offer().unwrap().unwrap().state, handing);
        // Fenced, with no successor yet: the shape is final, withdrawn.
        c.handoff.close(run).unwrap();
        // A lookup that is not the predecessor's never withdraws.
        assert_eq!(lookup(false), Answer::Pending);
        assert_eq!(c.handoff.offer().unwrap().unwrap().state, handing);
        let successor = *ufoid();
        c.handoff.open(successor, 0).unwrap();
        assert_eq!(lookup(true), Answer::NotSubmitted);
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Withdrawn
        );
        // A replay answers as it stands, without reading the record again;
        // the old run takes no custody again and hands nothing off.
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, no_transcript)
                .unwrap(),
            Answer::NotSubmitted
        );
        assert!(c.handoff.open(run, 0).is_err());
        assert_eq!(hand(&c, run, Path::Hook), None);
        // The successor's fresh delivery is prepared, handed off by its own
        // hook, and accepted on its own presentation.
        let next = Offer {
            delivery: *ufoid(),
            binding: *ufoid(),
            run: successor,
            ..c.offer.clone()
        };
        assert_eq!(c.handoff.deliver(next.clone()).unwrap(), Answer::Pending);
        let again = hand(&c, successor, Path::Hook).unwrap();
        assert_eq!(again, presented_text(next.delivery, &next.report));
        let later = lines(&[hook_step(1, &again), model(2)]);
        assert_eq!(
            c.handoff
                .lookup(next.binding, next.delivery, false, |_| Ok(later))
                .unwrap(),
            Answer::Accepted {
                turn: "4a9cc36d:1".to_owned()
            }
        );
    }

    /// An exact presentation wins over a later checkpoint: the model call
    /// read the text, and the summary after it changes nothing.
    #[test]
    fn a_presentation_before_a_checkpoint_is_accepted_as_before() {
        let c = case(0);
        let text = handed_then_replaced(&c, Path::Hook);
        assert_eq!(
            replaced_lookup(
                &c,
                lines(&[hook_step(1, &text), model(2), checkpoint(3), model(4)])
            ),
            Answer::Accepted {
                turn: "4a9cc36d:1".to_owned()
            }
        );
    }

    /// Anything short of the exact shape stays held: a checkpoint that does
    /// not come right after the ingress, one not done, a user event instead
    /// of the hook, the text quoted or recorded twice, an ingress cut short,
    /// evidence before the run's part, or no record.
    #[test]
    fn only_the_exact_hook_then_checkpoint_shape_withdraws() {
        let held = |path: Path, whole: &dyn Fn(&str) -> String| {
            let c = case(0);
            let text = handed_then_replaced(&c, path);
            let answer = replaced_lookup(&c, whole(&text));
            let state = c.handoff.offer().unwrap().unwrap().state;
            (answer, state)
        };
        let handing = |path| (Answer::Held, OfferState::Handing(path));
        // Control: the exact shape is withdrawn.
        assert_eq!(
            held(Path::Hook, &|t| lines(&[hook_step(1, t), checkpoint(2)])),
            (Answer::NotSubmitted, OfferState::Withdrawn)
        );
        let notification = step(
            2,
            "SYSTEM",
            "SYSTEM_MESSAGE",
            &format!(
                "<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-26T17:18:31Z task finished{HOOK_TAIL}"
            ),
        );
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t),
                notification.clone(),
                checkpoint(3)
            ])),
            (Answer::NotSubmitted, OfferState::Withdrawn)
        );
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t),
                notification.clone(),
                checkpoint(4)
            ])),
            handing(Path::Hook)
        );
        // A step between them, or a gap in the step indices.
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t),
                step(2, "SYSTEM", "SYSTEM_MESSAGE", "x"),
                checkpoint(3)
            ])),
            handing(Path::Hook)
        );
        assert_eq!(
            held(Path::Hook, &|t| lines(&[hook_step(1, t), checkpoint(3)])),
            handing(Path::Hook)
        );
        // The checkpoint before the ingress, or not done.
        assert_eq!(
            held(Path::Hook, &|t| lines(&[checkpoint(1), hook_step(2, t)])),
            handing(Path::Hook)
        );
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t),
                checkpoint(2).replace("\"DONE\"", "\"RUNNING\"")
            ])),
            handing(Path::Hook)
        );
        // Handed off on stdin: the same shape with a user event is held.
        assert_eq!(
            held(Path::Stdin, &|t| lines(&[input_step(1, t), checkpoint(2)])),
            handing(Path::Stdin)
        );
        // Handed off on stdin, its record showing the hook's shape: the
        // sidecar's path decides, not the record alone.
        assert_eq!(
            held(Path::Stdin, &|t| lines(&[hook_step(1, t), checkpoint(2)])),
            handing(Path::Stdin)
        );
        // A line that is not a step, between them in the file, with the
        // indices still consecutive.
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t),
                "{\"step_index\":".to_owned(),
                checkpoint(2)
            ])),
            handing(Path::Hook)
        );
        // A last line with no newline is read like any other: a second step
        // under the checkpoint's index there, or a line that is not a step.
        assert_eq!(
            held(Path::Hook, &|t| format!(
                "{}{}",
                lines(&[hook_step(1, t), checkpoint(2)]),
                model(2)
            )),
            handing(Path::Hook)
        );
        assert_eq!(
            held(Path::Hook, &|t| format!(
                "{}{{\"step_index\":3,",
                lines(&[hook_step(1, t), checkpoint(2)])
            )),
            handing(Path::Hook)
        );
        // The hook's own step not done.
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t).replace("\"DONE\"", "\"RUNNING\""),
                checkpoint(2)
            ])),
            handing(Path::Hook)
        );
        // A hook offer whose record shows a user event is not its hook.
        assert_eq!(
            held(Path::Hook, &|t| lines(&[input_step(1, t), checkpoint(2)])),
            handing(Path::Hook)
        );
        // The text recorded twice, or quoted elsewhere in the run's part.
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t),
                checkpoint(2),
                hook_step(3, t)
            ])),
            handing(Path::Hook)
        );
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t),
                checkpoint(2),
                quoting_step(3, t)
            ])),
            handing(Path::Hook)
        );
        // Two records under one step index.
        assert_eq!(
            held(Path::Hook, &|t| lines(&[
                hook_step(1, t),
                checkpoint(2),
                model(2)
            ])),
            handing(Path::Hook)
        );
        // An ingress whose fields were cut short.
        assert_eq!(
            held(Path::Hook, &|t| {
                let mut ingress: serde_json::Value =
                    serde_json::from_str(&hook_step(1, t)).unwrap();
                ingress["truncated_fields"] = serde_json::json!(["content"]);
                lines(&[ingress.to_string(), checkpoint(2)])
            }),
            handing(Path::Hook)
        );
        // Nothing recorded, or no record at all.
        assert_eq!(held(Path::Hook, &|_| String::new()), handing(Path::Hook));
        let c = case(0);
        handed_then_replaced(&c, Path::Hook);
        assert_eq!(
            c.handoff
                .lookup(c.offer.binding, c.offer.delivery, true, |_| bail!("gone"))
                .unwrap(),
            Answer::Held
        );
    }

    /// The shape recorded before the run's own part of a continued
    /// conversation is the earlier context's: held.
    #[test]
    fn a_checkpoint_before_the_runs_part_withdraws_nothing() {
        let c = case(0);
        let text = presented_text(c.offer.delivery, &c.offer.report);
        let earlier = lines(&[hook_step(1, &text), checkpoint(2)]);
        let whole = format!("{earlier}{}", lines(&[model(3)]));
        let run = c.offer.run;
        c.handoff.open(run, earlier.len() as u64).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        hand(&c, run, Path::Hook).unwrap();
        c.handoff.close(run).unwrap();
        c.handoff.open(*ufoid(), 0).unwrap();
        assert_eq!(replaced_lookup(&c, whole), Answer::Held);
    }

    /// A run that left custody without being fenced (another run opened
    /// over it) may still have a producer: its cut-off offer stays held.
    #[test]
    fn a_cut_off_offer_of_a_run_never_fenced_stays_held() {
        let c = case(0);
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        c.handoff.deliver(c.offer.clone()).unwrap();
        let text = hand(&c, run, Path::Hook).unwrap();
        c.handoff.open(*ufoid(), 0).unwrap();
        assert_eq!(
            replaced_lookup(&c, lines(&[hook_step(1, &text), checkpoint(2)])),
            Answer::Held
        );
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Handing(Path::Hook)
        );
    }

    fn recipient(dir: &FsPath) -> (Recipient, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let data = dir.join("profile");
        std::fs::create_dir(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let file = data.join(RECIPIENT_FILE);
        std::fs::write(
            &file,
            serde_json::json!({
                "zooid": "zooid",
                "state_dir": dir,
                "agy_home": dir.join("home"),
            })
            .to_string(),
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        (Recipient::load(&data).unwrap(), data)
    }

    fn request(offer: &Offer, report: Option<&str>, predecessor: Option<bool>) -> Vec<u8> {
        let mut value = serde_json::json!({
            "delivery": hex(offer.delivery),
            "binding": hex(offer.binding),
            "workspace": hex(*ufoid()),
            "persona": hex(*ufoid()),
            "run": hex(offer.run),
            "conversation": offer.conversation,
        });
        if let Some(report) = report {
            value["report"] = serde_json::json!(report);
        }
        if let Some(predecessor) = predecessor {
            value["predecessor"] = serde_json::json!(predecessor);
        }
        serde_json::to_vec(&value).unwrap()
    }

    /// The node's wire, end to end through the profile's recipient file:
    /// deliver answers pending, a live lookup pending until agy's own record
    /// shows it presented, then accepted with that turn; a predecessor
    /// lookup of a closed run's prepared offer answers not_submitted.
    #[test]
    fn the_adapter_answers_the_nodes_wire() {
        use std::os::unix::fs::PermissionsExt as _;
        let c = case(0);
        let dir = c.handoff.lock.parent().unwrap().to_owned();
        let (recipient, data) = recipient(&dir);
        assert_eq!(recipient.zooid, "zooid");
        let answer_of = |call, bytes: Vec<u8>| answer(&recipient, call, &bytes).unwrap();
        let wire = |offer: &Offer, status: &str, turn: Option<&str>| {
            serde_json::json!({
                "delivery": hex(offer.delivery),
                "binding": hex(offer.binding),
                "status": status,
                "turn": turn,
            })
        };
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        assert_eq!(
            answer_of(
                Call::Deliver,
                request(&c.offer, Some(&c.offer.report), None)
            ),
            wire(&c.offer, "pending", None)
        );
        assert_eq!(
            answer_of(Call::Lookup, request(&c.offer, None, None)),
            wire(&c.offer, "pending", None)
        );
        let text = hand(&c, run, Path::Hook).unwrap();
        let logs = dir.join("home/.gemini/antigravity-cli/brain/4a9cc36d/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("transcript_full.jsonl"),
            lines(&[model(0), hook_step(1, &text), model(2)]),
        )
        .unwrap();
        assert_eq!(
            answer_of(Call::Lookup, request(&c.offer, None, Some(false))),
            wire(&c.offer, "accepted", Some("4a9cc36d:1"))
        );

        // A second run's prepared offer, its custody closed: not_submitted.
        let next = Offer {
            delivery: *ufoid(),
            binding: *ufoid(),
            run: *ufoid(),
            ..c.offer.clone()
        };
        c.handoff.open(next.run, 0).unwrap();
        answer_of(Call::Deliver, request(&next, Some("News: two.\n"), None));
        c.handoff.close(next.run).unwrap();
        assert_eq!(
            answer_of(Call::Lookup, request(&next, None, Some(true))),
            wire(&next, "not_submitted", None)
        );
        // A new delivery for that fenced run: refused before prepare.
        let late = Offer {
            delivery: *ufoid(),
            ..next.clone()
        };
        assert_eq!(
            answer_of(Call::Deliver, request(&late, Some("News: three.\n"), None)),
            wire(&late, "refused_before_prepare", None)
        );

        // Not the wire's shape: an error, never an answer.
        for bad in [
            request(&next, None, None)[..10].to_vec(),
            request(&next, Some("x"), Some(true)),
            br#"{"delivery":"x"}"#.to_vec(),
        ] {
            assert!(answer(&recipient, Call::Lookup, &bad).is_err());
        }
        assert!(answer(&recipient, Call::Deliver, &request(&next, None, None)).is_err());
        let mut extra: serde_json::Value =
            serde_json::from_slice(&request(&next, None, None)).unwrap();
        extra["other"] = serde_json::json!(1);
        assert!(answer(
            &recipient,
            Call::Lookup,
            &serde_json::to_vec(&extra).unwrap()
        )
        .is_err());

        // A profile that is not private is refused.
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert!(Recipient::load(&data).is_err());
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(
            data.join(RECIPIENT_FILE),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        assert!(Recipient::load(&data).is_err());
    }

    /// The production path: the node's lookup through the profile's
    /// recipient file reads agy's transcript itself. A hook offer cut off by
    /// a checkpoint is pending while its run is live and not_submitted, and
    /// withdrawn, once that run is fenced and the lookup is the
    /// predecessor's; the old run's replay answers the same.
    #[test]
    fn the_wire_withdraws_a_hook_offer_cut_off_by_a_checkpoint() {
        let c = case(0);
        let dir = c.handoff.lock.parent().unwrap().to_owned();
        let (recipient, _data) = recipient(&dir);
        let answer_of = |predecessor| {
            answer(
                &recipient,
                Call::Lookup,
                &request(&c.offer, None, Some(predecessor)),
            )
            .unwrap()["status"]
                .clone()
        };
        let run = c.offer.run;
        c.handoff.open(run, 0).unwrap();
        answer(
            &recipient,
            Call::Deliver,
            &request(&c.offer, Some(&c.offer.report), None),
        )
        .unwrap();
        let text = hand(&c, run, Path::Hook).unwrap();
        let logs = dir.join("home/.gemini/antigravity-cli/brain/4a9cc36d/.system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("transcript_full.jsonl"),
            lines(&[model(0), hook_step(1, &text), checkpoint(2), model(3)]),
        )
        .unwrap();
        assert_eq!(answer_of(false), "pending");
        assert_eq!(answer_of(true), "held");
        c.handoff.close(run).unwrap();
        c.handoff.open(*ufoid(), 0).unwrap();
        assert_eq!(answer_of(true), "not_submitted");
        assert_eq!(
            c.handoff.offer().unwrap().unwrap().state,
            OfferState::Withdrawn
        );
        // The transcript gone, the replay answers as it stands.
        std::fs::remove_file(logs.join("transcript_full.jsonl")).unwrap();
        assert_eq!(answer_of(true), "not_submitted");
    }

    /// A Claude recipient's profile, its projects in `dir/projects`.
    fn claude_recipient(dir: &FsPath, extra: serde_json::Value) -> Result<Recipient> {
        use std::os::unix::fs::PermissionsExt as _;
        let data = dir.join("claude-profile");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut value = serde_json::json!({
            "zooid": "zooid",
            "state_dir": dir,
            "provider": "claude",
            "claude_projects": dir.join("projects"),
        });
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        let file = data.join(RECIPIENT_FILE);
        std::fs::write(&file, value.to_string()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        Recipient::load(&data)
    }

    /// The node's wire for a Claude recipient: the conversation is the
    /// session, and a handed-off offer is accepted only once the session's
    /// transcript, from where it stood at the hand-off, holds the offer's
    /// delivery line in a user text and then a real answer. A failed call's
    /// synthetic answer, a receipt, a tool's result or an earlier mention
    /// count for nothing; once accepted, it stays so.
    #[test]
    fn a_claude_recipient_accepts_only_its_sessions_own_evidence() {
        let c = case(0);
        let dir = c.handoff.lock.parent().unwrap().to_owned();
        let recipient = claude_recipient(&dir, serde_json::json!({})).unwrap();
        assert_eq!(
            recipient.transcripts,
            Transcripts::Claude {
                projects: dir.join("projects")
            }
        );
        let session = "11111111-2222-4333-8444-555555555555";
        let offer = Offer {
            conversation: session.to_owned(),
            ..c.offer.clone()
        };
        let status = |predecessor| {
            answer(
                &recipient,
                Call::Lookup,
                &request(&offer, None, Some(predecessor)),
            )
            .unwrap()
        };
        let run = offer.run;
        c.handoff.open(run, 0).unwrap();
        answer(
            &recipient,
            Call::Deliver,
            &request(&offer, Some(&offer.report), None),
        )
        .unwrap();
        let transcript = dir.join("projects/-lane").join(format!("{session}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let line = |value: serde_json::Value| format!("{value}\n");
        let user = |text: &str| {
            line(serde_json::json!({"type":"user","message":{"role":"user",
                "content":[{"type":"text","text": text}]}}))
        };
        let answered = line(serde_json::json!({"type":"assistant","message":{"content":[]}}));
        let nonce = delivery_line(offer.delivery);
        // Before the hand-off: a mention of it, and an answer.
        std::fs::write(&transcript, format!("{}{answered}", user(&nonce))).unwrap();
        let from = std::fs::metadata(&transcript).unwrap().len();
        // Its turn ended: its feeder stamps it idle.
        c.handoff.stopped(run, true).unwrap();
        let mut written = None;
        assert!(c
            .handoff
            .hand_off_from(run, from, |text| {
                written = Some(text.to_owned());
                Ok(())
            })
            .unwrap());
        let written = written.unwrap();
        assert_eq!(written, presented_text(offer.delivery, &offer.report));
        assert_eq!(c.handoff.offer().unwrap().unwrap().from, from);
        assert_eq!(
            status(false)["status"],
            "pending",
            "nothing after the hand-off"
        );
        let append = |text: String| {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        };
        // A receipt, a tool's result, a failed call's answer: no evidence.
        append(line(
            serde_json::json!({"type":"queue-operation","content": written}),
        ));
        append(line(
            serde_json::json!({"type":"user","message":{"content":[
            {"type":"tool_result","content": written}]}}),
        ));
        let presented_at = std::fs::metadata(&transcript).unwrap().len();
        append(user(&written));
        append(line(
            serde_json::json!({"type":"assistant","isApiErrorMessage":true,
            "message":{"content":[{"type":"text","text":"API Error: overloaded"}]}}),
        ));
        assert_eq!(status(false)["status"], "pending");
        assert_eq!(
            status(true)["status"],
            "held",
            "handed off: never not_submitted"
        );
        append(answered.clone());
        let accepted = status(false);
        assert_eq!(accepted["status"], "accepted", "{accepted}");
        assert_eq!(accepted["turn"], format!("{session}:{presented_at}"));
        // Accepted once; it stays so, whatever the file does afterwards.
        std::fs::remove_file(&transcript).unwrap();
        assert_eq!(status(false), accepted);
        assert_eq!(
            answer(
                &recipient,
                Call::Deliver,
                &request(&offer, Some(&offer.report), None)
            )
            .unwrap(),
            accepted
        );
    }

    /// A recipient file names its provider's locator and no other's; one
    /// that names no provider is agy's, as every one was before.
    #[test]
    fn a_recipient_names_its_providers_locator_only() {
        let dir = tempfile::tempdir().unwrap();
        let (agy, _) = recipient(dir.path());
        assert_eq!(
            agy.transcripts,
            Transcripts::Agy {
                home: dir.path().join("home")
            }
        );
        for extra in [
            serde_json::json!({"agy_home": dir.path().join("home")}),
            serde_json::json!({"provider": "codex"}),
            serde_json::json!({"provider": 1}),
            serde_json::json!({"claude_projects": "relative"}),
        ] {
            assert!(
                claude_recipient(dir.path(), extra.clone()).is_err(),
                "{extra}"
            );
        }
        assert!(claude_recipient(dir.path(), serde_json::json!({"provider": "agy"})).is_err());
    }

    #[test]
    fn withdraw_fenced_prepared_requires_exact_tuple_fence_and_no_custody() {
        let dir = tempfile::tempdir().unwrap();
        let handoff = Handoff::new(dir.path(), "reconcile-prepared");
        let run1 = *ufoid();
        let binding1 = *ufoid();
        let delivery1 = *ufoid();
        let report1 = "report for run1";
        let conv1 = "conv-1";

        handoff.open(run1, 0).unwrap();
        let offer = Offer {
            delivery: delivery1,
            binding: binding1,
            run: run1,
            conversation: conv1.into(),
            from: 0,
            report: report1.into(),
            state: OfferState::Prepared,
        };
        assert_eq!(handoff.deliver(offer.clone()).unwrap(), Answer::Pending);

        // Live custody refuses.
        assert!(handoff
            .withdraw_fenced_prepared(binding1, delivery1, run1, conv1, report1)
            .is_err());

        // Close run1 (fenced, live = None).
        handoff.close(run1).unwrap();

        // Tuple mismatches refuse without mutating state.
        assert!(handoff
            .withdraw_fenced_prepared(*ufoid(), delivery1, run1, conv1, report1)
            .is_err());
        assert!(handoff
            .withdraw_fenced_prepared(binding1, *ufoid(), run1, conv1, report1)
            .is_err());
        assert!(handoff
            .withdraw_fenced_prepared(binding1, delivery1, *ufoid(), conv1, report1)
            .is_err());
        assert!(handoff
            .withdraw_fenced_prepared(binding1, delivery1, run1, "other-conv", report1)
            .is_err());
        assert!(handoff
            .withdraw_fenced_prepared(binding1, delivery1, run1, conv1, "other report")
            .is_err());
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            OfferState::Prepared
        );

        // Another run holding custody also refuses even though run1 is fenced.
        let run2 = *ufoid();
        handoff.open(run2, 0).unwrap();
        assert!(handoff
            .withdraw_fenced_prepared(binding1, delivery1, run1, conv1, report1)
            .is_err());
        handoff.close(run2).unwrap();

        // Exact original tuple succeeds and is idempotent on retry.
        handoff
            .withdraw_fenced_prepared(binding1, delivery1, run1, conv1, report1)
            .unwrap();
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            OfferState::Withdrawn
        );
        handoff
            .withdraw_fenced_prepared(binding1, delivery1, run1, conv1, report1)
            .unwrap();

        // Fresh run can now deliver cleanly.
        let run3 = *ufoid();
        handoff.open(run3, 0).unwrap();
        let next = Offer {
            delivery: *ufoid(),
            binding: *ufoid(),
            run: run3,
            conversation: "conv-3".into(),
            from: 0,
            report: "fresh report".into(),
            state: OfferState::Prepared,
        };
        assert_eq!(handoff.deliver(next.clone()).unwrap(), Answer::Pending);

        // Handed-off offer refuses withdrawal even after fencing.
        assert!(handoff.hand_off(run3, Path::Hook, |_| Ok(())).unwrap());
        handoff.close(run3).unwrap();
        assert!(handoff
            .withdraw_fenced_prepared(
                next.binding,
                next.delivery,
                next.run,
                &next.conversation,
                &next.report,
            )
            .is_err());
    }

    #[test]
    fn hand_off_stdin_not_submitted_withdraws_and_preserves_successor_custody() {
        let dir = tempfile::tempdir().unwrap();
        let handoff = Handoff::new(dir.path(), "stdin-race");

        // Case 1: Normal zero-byte NotSubmitted withdraws offer and fences run.
        let run1 = *ufoid();
        let binding1 = *ufoid();
        let delivery1 = *ufoid();
        handoff.open(run1, 0).unwrap();
        handoff.stopped(run1, true).unwrap();
        let offer1 = Offer {
            delivery: delivery1,
            binding: binding1,
            run: run1,
            conversation: "conv-1".into(),
            from: 0,
            report: "News: one".into(),
            state: OfferState::Prepared,
        };
        assert_eq!(handoff.deliver(offer1).unwrap(), Answer::Pending);
        assert!(handoff
            .hand_off_stdin(run1, |_| {
                Err(StdinWriteError::NotSubmitted(anyhow::anyhow!(
                    "broken pipe at 0"
                )))
            })
            .is_err());
        assert_eq!(handoff.custody().unwrap(), None);
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            OfferState::Withdrawn
        );
        assert_eq!(
            handoff
                .lookup(binding1, delivery1, true, |_| Ok(String::new()))
                .unwrap(),
            Answer::NotSubmitted
        );

        // Case 2: Concurrent parent fences run2 and successor run3 takes
        // custody while write is in flight; NotSubmitted withdraws run2's
        // offer without disturbing run3's custody.
        let run2 = *ufoid();
        let run3 = *ufoid();
        let binding2 = *ufoid();
        let delivery2 = *ufoid();
        handoff.open(run2, 0).unwrap();
        handoff.stopped(run2, true).unwrap();
        let offer2 = Offer {
            delivery: delivery2,
            binding: binding2,
            run: run2,
            conversation: "conv-2".into(),
            from: 0,
            report: "News: two".into(),
            state: OfferState::Prepared,
        };
        assert_eq!(handoff.deliver(offer2).unwrap(), Answer::Pending);
        assert!(handoff
            .hand_off_stdin(run2, |_| {
                handoff.close(run2).unwrap();
                handoff.open(run3, 42).unwrap();
                Err(StdinWriteError::NotSubmitted(anyhow::anyhow!(
                    "broken pipe at 0"
                )))
            })
            .is_err());
        assert_eq!(handoff.custody().unwrap(), Some(run3));
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            OfferState::Withdrawn
        );
        assert_eq!(
            handoff
                .lookup(binding2, delivery2, true, |_| Ok(String::new()))
                .unwrap(),
            Answer::NotSubmitted
        );

        // Case 3: Ambiguous leaves Handing(Stdin) held.
        let binding3 = *ufoid();
        let delivery3 = *ufoid();
        handoff.stopped(run3, true).unwrap();
        let offer3 = Offer {
            delivery: delivery3,
            binding: binding3,
            run: run3,
            conversation: "conv-3".into(),
            from: 0,
            report: "News: three".into(),
            state: OfferState::Prepared,
        };
        assert_eq!(handoff.deliver(offer3).unwrap(), Answer::Pending);
        assert!(handoff
            .hand_off_stdin(run3, |_| {
                Err(StdinWriteError::Ambiguous(anyhow::anyhow!("partial write")))
            })
            .is_err());
        assert_eq!(handoff.custody().unwrap(), Some(run3));
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            OfferState::Handing(Path::Stdin)
        );
        handoff.close(run3).unwrap();
        assert_eq!(
            handoff
                .lookup(binding3, delivery3, true, |_| Ok(String::new()))
                .unwrap(),
            Answer::Held
        );
    }

    #[test]
    fn hand_off_stdin_not_submitted_surfaces_withdrawal_errors() {
        // Case 1: Sidecar write/rename fails while withdrawing an unwritten offer.
        let dir = tempfile::tempdir().unwrap();
        let handoff = Handoff::new(dir.path(), "stdin-err-io");
        let run1 = *ufoid();
        let binding1 = *ufoid();
        let delivery1 = *ufoid();
        handoff.open(run1, 0).unwrap();
        handoff.stopped(run1, true).unwrap();
        let offer1 = Offer {
            delivery: delivery1,
            binding: binding1,
            run: run1,
            conversation: "conv-io".into(),
            from: 0,
            report: "News: io".into(),
            state: OfferState::Prepared,
        };
        assert_eq!(handoff.deliver(offer1).unwrap(), Answer::Pending);
        let tmp_blocker = dir.path().join("stdin-err-io.offer.json.tmp");
        let err = handoff
            .hand_off_stdin(run1, |_| {
                std::fs::create_dir(&tmp_blocker).unwrap();
                Err(StdinWriteError::NotSubmitted(anyhow::anyhow!(
                    "broken pipe at 0"
                )))
            })
            .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("broken pipe at 0"), "{message}");
        assert!(
            message.contains("withdrawing the unwritten offer also failed"),
            "{message}"
        );
        assert_eq!(
            handoff.offer().unwrap().unwrap().state,
            OfferState::Handing(Path::Stdin)
        );
        std::fs::remove_dir(&tmp_blocker).unwrap();

        // Case 2: Sidecar becomes unreadable/corrupt while write is in flight.
        let handoff2 = Handoff::new(dir.path(), "stdin-err-corrupt");
        let run2 = *ufoid();
        let binding2 = *ufoid();
        let delivery2 = *ufoid();
        handoff2.open(run2, 0).unwrap();
        handoff2.stopped(run2, true).unwrap();
        let offer2 = Offer {
            delivery: delivery2,
            binding: binding2,
            run: run2,
            conversation: "conv-corrupt".into(),
            from: 0,
            report: "News: corrupt".into(),
            state: OfferState::Prepared,
        };
        assert_eq!(handoff2.deliver(offer2).unwrap(), Answer::Pending);
        let sidecar_path = dir.path().join("stdin-err-corrupt.offer.json");
        let err2 = handoff2
            .hand_off_stdin(run2, |_| {
                std::fs::write(&sidecar_path, b"{not json").unwrap();
                Err(StdinWriteError::NotSubmitted(anyhow::anyhow!(
                    "broken pipe at 0"
                )))
            })
            .unwrap_err();
        let message2 = format!("{err2:#}");
        assert!(message2.contains("broken pipe at 0"), "{message2}");
        assert!(
            message2.contains("withdrawing the unwritten offer also failed"),
            "{message2}"
        );
        assert!(message2.contains("cannot be read"), "{message2}");
    }
}
