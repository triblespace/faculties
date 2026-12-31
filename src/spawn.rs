//! Task zooids started from a brief, each in its own systemd user unit.
//!
//! One input fixes the whole zooid: the brief. Its blob handle names the
//! spawn (the first 32 bits of the handle as two proquints, after the
//! colony's label when the spawner has one colony), it tints the memory
//! cover the zooid wakes into, and it is the prompt. An identical brief
//! relaunches the same zooid under the name it was first given; a changed
//! brief is a new one.
//! `zooid goal` renders the brief from a goal's current revision, so
//! a new note on the goal makes a new zooid.
//!
//! This module holds the pure parts: naming, the fragments a launch and a
//! settlement publish, the opening context, and the unit script. Everything
//! that touches the pile, Relations, Message or systemd is in [`operations`].

pub mod agy;
pub mod claude_feed;
pub mod cli;
pub mod codex_feed;
pub mod colony;
pub mod continuation;
pub mod cover;
pub mod declaration;
pub(crate) mod demand;
pub mod drive_task;
pub mod handoff;
mod hosted;
pub mod lived;
pub mod mcp;
pub mod occurrence;
pub mod operations;
pub mod peers;
pub mod rebrief;
mod rights;
pub mod wake_files;

pub use colony::{
    colony_view, render_colony, render_colony_with, ColonyOptions, ColonyRole, ColonyRoles,
    ColonyView, Evidence, ParentSource, ParentView,
};
pub use declaration::{
    placed, workdir_root, Declaration, DeclareRequest, DeclareWish, Declared, DeclaredZooid,
    Declaring, DespawnRequest, Despawning, LaunchWish, OccurrenceWish, PendingBeforeWrite, Place,
    PlaceWish, Placed, Placement, RealiseRequest, Realised, Refusal, SpawnRequest, Spawned,
    Standing, Submitted,
};
pub use operations::parent::{
    ChildExit, ChildSpec, Commit, Finished, LaunchRequest, UnfinishedRun,
};
pub use operations::{
    choose_fallback_provider, choose_provider, context_span, inbox_failure, login_account,
    next_context_due, validate_mcp_server_name, AgentEnd, AgentWatch, Choice, CoverWish, FeedEnd,
    FeedRequest, GoalRequest, HostedMcp, InboxAnswer, InboxHook, InboxRequest, LaunchConfig,
    Launched, Launcher, LibraryRenderer, NewsItem, NewsSource, NextContext, Offer, OrientNews,
    Provider, Renderer, RequestView, RunRequest, RunView, SettleRequest, Settled, Spawn, SpawnView,
    SystemdLauncher, UnitSpec, WaiterSpec, ZooidWish,
};
pub use rebrief::{BriefRequest, BriefRevision, Briefed, Briefing};

use anyhow::{bail, Result};
use triblespace::core::metadata;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::*;

use crate::schemas::archive::archive as archive_attrs;
use crate::schemas::blockdag;
use crate::schemas::imagine::imagine as imagine_attrs;
use crate::schemas::quota::quota as quota_attrs;
use crate::schemas::spawn::{spawn as attrs, KIND_RUN, KIND_SPAWN, TAG_RESIDENT_RUN};

pub type TextHandle = Inline<Handle<UTF8String>>;
pub type IntervalValue = Inline<NsTAIInterval>;
/// A host, named by an Ed25519 public key: the node's key, or on a node that
/// switched to a typed key the retained key's public half ([`Spawn::local_host`]).
/// A placement name only: it grants nothing, and it is not the node's /38
/// identity or a commit's author. Naming hosts by typed handle is goal 7df30368.
pub type HostKey = Inline<inlineencodings::ED25519PublicKey>;

/// Prefix of the unit a zooid runs in, before its name.
pub const UNIT_PREFIX: &str = "spawn-";
/// Suffix of the unit that waits for a resident's ended context to be gone and
/// starts its next one. A persona label has no `:`, so no zooid's own unit
/// is named like it.
pub const NEXT_CONTEXT_SUFFIX: &str = ":next";
/// Effort levels `claude --effort` accepts.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Bytes of topic text that tint the memory cover. WeMM embeds a query of at
/// most 256 token ids, framing and its terminal embedding token included, and
/// refuses a longer one rather than truncating it. Its tokenizer is byte-level
/// BPE, so no byte sequence costs more than one id per byte: 240 bytes fit
/// whatever the text is, with 16 ids left for the framing.
pub const ABOUT_BYTES: usize = 240;

const CONSONANTS: &[u8; 16] = b"bdfghjklmnprstvz";
const VOWELS: &[u8; 4] = b"aiou";

/// One 16-bit word as a proquint syllable group: consonant, vowel,
/// consonant, vowel, consonant, taking 4, 2, 4, 2 and 4 bits from the top
/// (Wilkerson, "A Proposal for Proquints", 2009).
pub fn proquint(word: u16) -> String {
    let c = |shift: u16| CONSONANTS[usize::from((word >> shift) & 0xF)] as char;
    let v = |shift: u16| VOWELS[usize::from((word >> shift) & 0x3)] as char;
    [c(12), v(10), c(6), v(4), c(0)].into_iter().collect()
}

/// Big-endian 16-bit words as proquints joined by `-`.
pub fn proquints(bytes: &[u8]) -> String {
    bytes
        .chunks(2)
        .map(|pair| proquint(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)])))
        .collect::<Vec<_>>()
        .join("-")
}

/// The zooid's name for a brief handle: the first 32 bits of the hash.
pub fn name_for(brief: TextHandle) -> String {
    proquints(&brief.raw[..4])
}

/// The unit a zooid runs in.
pub fn unit_for(name: &str) -> String {
    format!("{UNIT_PREFIX}{name}")
}

/// The unit that starts a resident zooid's next context ([`NEXT_CONTEXT_SUFFIX`]).
pub fn next_context_unit_for(name: &str) -> String {
    format!("{UNIT_PREFIX}{name}{NEXT_CONTEXT_SUFFIX}")
}

/// A host key as 64 hex digits, the way `TRIBLESPACE_PEERS` writes it.
pub fn host_text(host: HostKey) -> String {
    hex::encode(host.raw)
}

/// `blake3:<hex>` for a handle, as other faculties print one.
pub fn handle_text(handle: TextHandle) -> String {
    format!("blake3:{}", hex::encode(handle.raw))
}

/// The handle a text has, with no store involved.
pub fn text_handle(text: &str) -> TextHandle {
    Fragment::empty().put::<UTF8String, _>(text.to_owned())
}

/// A zooid's name: the colony's label, when it has one, before the
/// proquints of its brief (`aurora-kuvud-dajiz`). The name is chosen once,
/// when the zooid is first named, and stored; nothing recomputes it.
pub fn prefixed_name(prefix: Option<&str>, brief: TextHandle) -> String {
    match prefix {
        Some(prefix) => format!("{prefix}-{}", name_for(brief)),
        None => name_for(brief),
    }
}

/// A spawn's intrinsic core: the brief alone. Returns the fragment, the
/// spawn id and the brief handle.
pub fn spawn_core(brief: &str) -> Result<(Fragment, Id, TextHandle)> {
    if brief.trim().is_empty() {
        bail!("the brief is empty");
    }
    let mut fragment = Fragment::empty();
    let handle = fragment.put::<UTF8String, _>(brief.to_owned());
    let core = entity! { _ @
        metadata::tag: KIND_SPAWN,
        attrs::brief: handle,
    };
    let id = core.root().expect("a spawn has one intrinsic root");
    fragment += core;
    Ok((fragment, id, handle))
}

/// A spawn's name, annotating it, and the colony it was taken from.
pub fn name_fragment(spawn: Id, name: &str, origin_colony: Option<Id>) -> Fragment {
    let mut fragment = Fragment::empty();
    let name_handle = fragment.put::<UTF8String, _>(name.to_owned());
    fragment += entity! { ExclusiveId::force_ref(&spawn) @
        attrs::name: name_handle,
        attrs::origin_colony?: origin_colony,
    };
    fragment
}

/// A spawn with its unprefixed name: [`spawn_core`] and [`name_fragment`].
/// Returns the fragment, the spawn id, the brief handle and the name.
pub fn spawn_fragment(brief: &str) -> Result<(Fragment, Id, TextHandle, String)> {
    let (mut fragment, id, handle) = spawn_core(brief)?;
    let name = name_for(handle);
    fragment += name_fragment(id, &name, None);
    Ok((fragment, id, handle, name))
}

/// The goal revision a brief was rendered from, annotating the spawn.
pub fn goal_fragment(spawn: Id, goal: Id, revision: &[Id]) -> Fragment {
    let revision = revision.to_vec();
    entity! { ExclusiveId::force_ref(&spawn) @
        attrs::goal: goal,
        attrs::goal_revision*: revision,
    }
}

/// What one launch knows when it starts.
#[derive(Clone, Debug)]
pub struct RunFacts {
    pub spawn: Id,
    pub started_at: IntervalValue,
    pub persona: Id,
    pub spawner: Id,
    pub unit: String,
    pub workdir: String,
    pub effort: String,
    /// The prompt file, exactly as it was written: the first input of every
    /// provider but the local executor ([`crate::schemas::spawn`]'s `prompt`).
    pub prompt: String,
    /// The wake given to read by tools, when the first input lists its parts
    /// instead of holding it ([`wake_files`]).
    pub wake: Option<String>,
    pub provider: String,
    pub provider_reason: String,
    /// The quota account the run's login draws on, the opaque digest the
    /// quota faculty records for it (`quota::account`); `None` when the
    /// login names none here. A next context runs on the same account.
    pub account: Option<String>,
    /// The model the agent was told to use; `None` when none was configured.
    pub model: Option<String>,
    /// Why no model was named, when `model` is `None`.
    pub model_unset: Option<String>,
    /// Why the recollection is untinted, when its topic query failed.
    pub untinted: Option<String>,
    /// The archived node a local run continues its zooid's history from.
    pub resumes: Option<Id>,
    /// How the cover was sized, when the launch asked for a share of the
    /// context window (`--cover`).
    pub cover: Option<cover::CoverRecord>,
    /// A run launched with `--resident`, tagged [`TAG_RESIDENT_RUN`]. A record
    /// only: no lifecycle decision reads it.
    pub resident: bool,
    /// The context whose end started this one by itself ([`attrs::previous_life`]).
    pub previous_context: Option<Id>,
}

/// A run: the spawn and start time as its intrinsic core, the rest as
/// annotations. Returns the fragment and the run id.
pub fn run_fragment(run: &RunFacts) -> (Fragment, Id) {
    let core = entity! { _ @
        metadata::tag: KIND_RUN,
        attrs::of: run.spawn,
        metadata::started_at: run.started_at,
    };
    let id = core.root().expect("a run has one intrinsic root");
    let mut fragment = Fragment::empty();
    fragment += core;
    let unit = fragment.put::<UTF8String, _>(run.unit.clone());
    let workdir = fragment.put::<UTF8String, _>(run.workdir.clone());
    let effort = fragment.put::<UTF8String, _>(run.effort.clone());
    let prompt = fragment.put::<UTF8String, _>(run.prompt.clone());
    let provider = fragment.put::<UTF8String, _>(run.provider.clone());
    let provider_reason = fragment.put::<UTF8String, _>(run.provider_reason.clone());
    let wake = run
        .wake
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    let untinted = run
        .untinted
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    let model = run
        .model
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    let model_unset = run
        .model_unset
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    let account = run
        .account
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    fragment += entity! { ExclusiveId::force_ref(&id) @
        attrs::persona: run.persona,
        archive_attrs::author: run.spawner,
        attrs::unit: unit,
        attrs::workdir: workdir,
        attrs::effort: effort,
        attrs::prompt: prompt,
        attrs::wake?: wake,
        attrs::provider: provider,
        attrs::provider_reason: provider_reason,
        quota_attrs::account?: account,
        attrs::untinted?: untinted,
        attrs::model?: model,
        attrs::model_unset?: model_unset,
        attrs::resumes?: run.resumes,
        attrs::previous_life?: run.previous_context,
    };
    if run.resident {
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::tag: TAG_RESIDENT_RUN };
    }
    if let Some(cover) = &run.cover {
        fragment += cover_fragment(id, cover);
    }
    (fragment, id)
}

/// How a run's cover was sized, annotating the run.
pub fn cover_fragment(run: Id, cover: &cover::CoverRecord) -> Fragment {
    let mut fragment = Fragment::empty();
    let source = fragment.put::<UTF8String, _>(cover.window_source.clone());
    let summary = fragment.put::<UTF8String, _>(cover.summary.clone());
    let reduction = cover
        .reduction
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    let calibration = cover.calibration.as_ref();
    let basis =
        calibration.map(|calibration| fragment.put::<UTF8String, _>(calibration.basis.clone()));
    let count = |value: Option<usize>| value.map(|value| value as u64);
    fragment += entity! { ExclusiveId::force_ref(&run) @
        attrs::cover_percent: cover.percent,
        attrs::window?: cover.window,
        attrs::window_source: source,
        attrs::chars_per_token?: calibration.map(|calibration| calibration.chars_per_token),
        attrs::chars_per_token_n?: calibration.and_then(|calibration| calibration.n),
        attrs::chars_per_token_basis?: basis,
        attrs::cover_target_chars?: count(cover.target_chars),
        attrs::fixed_chars?: count(cover.fixed_chars),
        attrs::memory_budget: cover.memory_budget as u64,
        attrs::cover_chars: cover.cover_chars as u64,
        attrs::prompt_tokens_estimate?: cover.estimate,
        attrs::headroom?: cover.headroom,
        attrs::cover_reduction?: reduction,
        attrs::cover_sizing: summary,
    };
    fragment
}

/// A note about a run that is not part of its end: the message settlement
/// sent, why a settlement step failed, the goal note of its launch.
pub fn run_annotation(
    run: Id,
    message: Option<Id>,
    settle_failure: Option<&str>,
    goal_note: Option<Id>,
) -> Fragment {
    let mut fragment = Fragment::empty();
    let failure = settle_failure.map(|text| fragment.put::<UTF8String, _>(text.to_owned()));
    fragment += entity! { ExclusiveId::force_ref(&run) @
        attrs::message?: message,
        attrs::settle_failure?: failure,
        attrs::goal_note?: goal_note,
    };
    fragment
}

/// How the zooid's main process ended, as systemd reports it to a
/// stop-post step (`EXIT_CODE`, `EXIT_STATUS`, `SERVICE_RESULT`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Exit {
    pub code: Option<u64>,
    pub signal: Option<String>,
    pub result: Option<String>,
}

impl Exit {
    /// `kind` is systemd's `EXIT_CODE` (`exited`, `killed`, `dumped`) and
    /// `status` its `EXIT_STATUS`: a number when exited, a signal name
    /// otherwise. Empty values are absent, not errors: a unit that never
    /// started its main process has neither.
    pub fn from_systemd(kind: &str, status: &str, result: &str) -> Self {
        let present = |value: &str| (!value.trim().is_empty()).then(|| value.trim().to_owned());
        let status = status.trim();
        let (code, signal) = match kind.trim() {
            "exited" => (status.parse().ok(), None),
            "" if status.parse::<u64>().is_ok() => (status.parse().ok(), None),
            _ => (None, present(status)),
        };
        Self {
            code,
            signal,
            result: present(result),
        }
    }

    /// `exit 0`, `signal KILL`, or the bare result when there is nothing else.
    pub fn describe(&self) -> String {
        let end = match (&self.code, &self.signal, &self.result) {
            (Some(code), _, _) => format!("exit {code}"),
            (None, Some(signal), _) => format!("signal {signal}"),
            (None, None, Some(result)) => result.clone(),
            (None, None, None) => "exit unknown".to_owned(),
        };
        match self.result.as_deref() {
            Some(TIMEOUT_RESULT) if end != TIMEOUT_RESULT => format!("{end}, {RUNTIME_LIMIT_NOTE}"),
            Some(TIMEOUT_RESULT) => RUNTIME_LIMIT_NOTE.to_owned(),
            _ => end,
        }
    }

    /// Whether the run ended as a success: exit 0, and, for a hosted run,
    /// not stopped by its runtime limit (an agent that exits 0 on the
    /// limit's SIGTERM did not finish). A `local` run lives in Drive's loop
    /// until it is interrupted, by its limit too, so exit 0 after that
    /// interrupt is its ordinary teardown.
    pub fn clean(&self, local: bool) -> bool {
        self.code == Some(0) && (local || self.result.as_deref() != Some(TIMEOUT_RESULT))
    }
}

/// systemd's `SERVICE_RESULT` when `RuntimeMaxSec` stopped the unit.
pub const TIMEOUT_RESULT: &str = "timeout";

/// How a run's end says its runtime limit stopped it.
pub const RUNTIME_LIMIT_NOTE: &str = "stopped at its runtime limit";

/// What a run's agent reported it used, read at settlement.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    /// The agent's own estimate from the prices in the run's configuration,
    /// not the provider's bill.
    pub cost_usd: Option<f64>,
}

/// The usage in vibe's `export.json` (`--output-dir`): `usage.*` and
/// `cost_usd`. A field vibe did not write is absent, not zero.
pub fn vibe_usage(export: &str) -> Result<Usage> {
    let value: serde_json::Value =
        serde_json::from_str(export).map_err(|error| anyhow::anyhow!("export.json: {error}"))?;
    let usage = &value["usage"];
    let count = |field: &str| usage[field].as_u64();
    let usage = Usage {
        input_tokens: count("input_tokens"),
        cached_input_tokens: count("cached_input_tokens"),
        output_tokens: count("output_tokens"),
        total_tokens: count("total_tokens"),
        cost_usd: value["cost_usd"].as_f64().filter(|cost| cost.is_finite()),
    };
    if usage == Usage::default() {
        bail!("export.json names no usage and no cost");
    }
    Ok(usage)
}

/// What the provider itself reported about a run's context, read at
/// settlement: the window for its model, the input tokens of its first
/// model call (overhead, prompt and cover in one total), and the
/// conversation it recorded, as the archive's `session/<id>` locator.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reported {
    pub context_window: Option<u64>,
    pub first_call_input_tokens: Option<u64>,
    pub source_locator: Option<String>,
    /// Usage the agent's own result reported (agy's), when no usage file
    /// is read. Recorded with the usage, not with these annotations.
    pub usage: Option<Usage>,
    /// agy's own result carried the context-limit hook's marker
    /// ([`agy::ended_by_limit`]). Not an annotation: settlement decides
    /// with it whether the context ended at its limit.
    pub limit_marker: bool,
    /// agy's own result reported the context full, or its compaction failed
    /// ([`agy::result_context_full`]).
    pub context_full: bool,
    /// agy's own result reported a provider-level error (quota, auth, outage)
    /// ([`agy::result_provider_error`]). Not an annotation in `settlement_fragment`;
    /// settlement writes `TAG_PROVIDER_ERROR_RUN` and `attrs::provider_error`.
    pub provider_error: Option<String>,
}

/// The end of a run, annotating the run itself. `report` is a hosted run's
/// final reply, or a local run's closing message when it left one; both are
/// recorded as the run's `report`.
pub fn settlement_fragment(
    run: Id,
    finished_at: IntervalValue,
    exit: &Exit,
    report: Option<&str>,
    usage: Option<&Usage>,
    reported: &Reported,
) -> (Fragment, Option<TextHandle>) {
    let mut fragment = Fragment::empty();
    let report = report.map(|text| fragment.put::<UTF8String, _>(text.to_owned()));
    let result = exit
        .result
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    let signal = exit
        .signal
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    fragment += entity! { ExclusiveId::force_ref(&run) @
        metadata::finished_at: finished_at,
        attrs::exit_code?: exit.code,
        attrs::result?: result,
        attrs::signal?: signal,
        attrs::report?: report,
    };
    if let Some(usage) = usage {
        fragment += entity! { ExclusiveId::force_ref(&run) @
            imagine_attrs::input_tokens?: usage.input_tokens,
            attrs::cached_input_tokens?: usage.cached_input_tokens,
            imagine_attrs::output_tokens?: usage.output_tokens,
            imagine_attrs::total_tokens?: usage.total_tokens,
            attrs::cost_usd?: usage.cost_usd,
        };
    }
    let annotated = Reported {
        usage: None,
        limit_marker: false,
        context_full: false,
        provider_error: None,
        ..reported.clone()
    };
    if annotated != Reported::default() {
        // The archive's own attribute, so a run and the receipts of the
        // conversation it recorded share one locator.
        let locator = reported
            .source_locator
            .as_ref()
            .map(|text| fragment.put::<UTF8String, _>(text.clone()));
        fragment += entity! { ExclusiveId::force_ref(&run) @
            attrs::context_window?: reported.context_window,
            attrs::first_call_input_tokens?: reported.first_call_input_tokens,
            blockdag::source_projection::source_locator?: locator,
        };
    }
    (fragment, report)
}

/// The fixed preamble that tells a zooid who it is. There are no kinds of
/// zooid (JP, 29 Nov 2026: "none are special in that sense"): every hosted
/// zooid is told the same lifecycle, and only what its provider can do
/// differs. `fed`: news arrives from the feeder or the node, between turns or
/// between two steps of one.
/// `wake_by_files`: its wake is not above but in files it reads
/// ([`wake_files`]). `previous`: the context this one follows, when it is a
/// next context ([`previous_context_text`]).
pub fn preamble(
    name: &str,
    spawner: &str,
    local: bool,
    fed: bool,
    wake_by_files: bool,
    previous: Option<&PreviousContext>,
) -> String {
    if local {
        return local_preamble(name, spawner, previous);
    }
    let news = if fed {
        "Colony news addressed to you (messages, and Discord lines in the channels that are \
         yours) arrives as a user message between your turns, or between two steps of one, \
         never inside a step. You need not poll for it. A \
         message comes at least once, now and then twice, and stays unread until you \
         `message_ack` it; anything else is shown as Orient sees it when the news is read."
            .to_owned()
    } else {
        format!(
            "Your name is also an address: {spawner} or another zooid may message you while you \
             work. Check between steps with `orient_poll` (persona {name}, peek true), answer \
             with `message_send` from {name}, and `message_ack` what you have handled."
        )
    };
    let (next, wake) = if wake_by_files {
        (
            "a wake rendered for it",
            "Your wake is the shared self, its memories recalled with this brief in mind: it is \
             in the files named under # Wake below, and you read all of it before anything \
             else.",
        )
    } else {
        (
            "the wake",
            "The wake above is the shared self, its memories recalled with this brief in mind.",
        )
    };
    let mut text = format!(
        "You are {name}, a zooid of this colony, started by {spawner} with the brief below. \
         Your name is your persona: PERSONA is set to it, and your faculty writes are \
         attributed to it. Your persona outlives this run: you are {name} before it and after \
         it. The brief is where you start, not a fence. When a run ends, its conversation is \
         archived and {spawner} is messaged with your last reply. Your context is never \
         summarised: running out of it is not an end and asks nothing of you. This context \
         ends before the window fills, and the next one wakes fresh into {next}, with this \
         conversation in the Archive to read as much of as it needs. Once a context is ending, no \
         tool runs any more. When you feel your purpose is fulfilled, you may despawn yourself: \
         `zooid despawn` (or the MCP tool `zooid_despawn`, name and persona {name}), with a \
         report if you want to leave one; a report is never required. Then no next context \
         starts. You have the faculties MCP tools, served for you alone. Their write tools \
         never read PERSONA, so pass {name} wherever a write tool takes `from`, `persona`, \
         `by` or `reader`. {news} {wake}\n"
    );
    if let Some(previous) = previous {
        text.push('\n');
        text.push_str(&previous_context_text(previous));
    }
    text
}

/// The one-turn host closes the run after the reply. The standing declaration
/// carries forward to the next occurrence.
fn scheduled_preamble(
    name: &str,
    spawner: &str,
    by_files: bool,
    previous: Option<&PreviousContext>,
) -> String {
    let wake = if by_files {
        "Read the complete wake from the files listed under # Wake before beginning."
    } else {
        "Your wake is above."
    };
    let mut text = format!(
        "You are {name}, the zooid scheduled by {spawner}. {wake} You have the faculties MCP tools. \
         Use {name} where a write takes a persona or sender. This run handles one scheduled turn. \
         Your final reply ends the run and reaches {spawner}. Leave your declaration standing \
         for the next occurrence. There is no news feed to wait on.\n"
    );
    if let Some(previous) = previous {
        text.push_str(&previous_context_text(previous));
    }
    text
}

/// Why a next context switched providers after a provider-level error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderSwitch {
    pub from_provider: String,
    pub error_reason: String,
    pub to_provider: String,
    pub choice_reason: String,
    /// The quota account chosen, when its login names one; the launch runs
    /// on this host's login for it.
    pub to_account: Option<String>,
}

/// The context a zooid's next context follows: its run, the conversation the run
/// recorded as the archive locates it (`session/<id>`, or `zooid/<name>` for
/// a native context), where a native context's own history ended, when it lived,
/// and where its journal stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviousContext {
    /// The zooid's name, for the reads it is told to make.
    pub name: String,
    pub run: Id,
    pub locators: Vec<String>,
    /// The node a native predecessor's history ended at when this context
    /// began: `zooid/<name>` moves on once this context archives, this does not.
    pub tail: Option<Id>,
    /// From the start of the run that began it to its end, TAI nanoseconds.
    pub lived: Option<(i128, i128)>,
    pub journal: JournalStop,
    /// The messages sent to the zooid that were still unacknowledged when
    /// this context started: told first, since a predecessor may have received
    /// them and ended before it could handle them.
    pub waiting: Waiting,
    /// Present when this context rolled over onto another provider because the
    /// predecessor ended on a provider error rather than at its context limit.
    pub provider_switch: Option<ProviderSwitch>,
    /// The predecessor's own node stopped it on the node's way down: it did
    /// not end at its limit, and the zooid did not choose that end.
    pub host_stopped: bool,
}

/// Messages sent to a zooid that it has not acknowledged, oldest first, as a
/// next context is told them; or why they could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Waiting {
    Messages {
        messages: Vec<WaitingMessage>,
        truncated: bool,
        notes: Vec<String>,
    },
    Unknown(String),
}

impl Waiting {
    pub fn messages(messages: Vec<WaitingMessage>) -> Self {
        Self::Messages {
            messages,
            truncated: false,
            notes: Vec::new(),
        }
    }
}

/// One unacknowledged message: its id, who sent it, and the start of its
/// text ([`WAITING_EXCERPT`] characters at most, on one line).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingMessage {
    pub id: Id,
    pub from: String,
    pub excerpt: String,
}

/// How much of an unacknowledged message a next context is shown: enough for a
/// finished zooid's message to name its run, short enough that a backlog
/// stays one read. The message itself arrives whole as news.
pub const WAITING_EXCERPT: usize = 400;

/// How many unacknowledged messages a next context is shown by name.
pub const WAITING_SHOWN: usize = 10;

impl WaitingMessage {
    /// `text` cut to [`WAITING_EXCERPT`] characters on one line.
    pub fn new(id: Id, from: &str, text: &str) -> Self {
        let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let excerpt = match line.char_indices().nth(WAITING_EXCERPT) {
            Some((cut, _)) => format!("{}…", &line[..cut]),
            None => line,
        };
        WaitingMessage {
            id,
            from: from.to_owned(),
            excerpt,
        }
    }
}

/// Where a predecessor's journal stopped within its context, read from what its
/// persona wrote ([`crate::schemas::archive::archive::author`] on a memory):
/// a starting hint, never a certificate of what was remembered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalStop {
    /// The newest memory the predecessor wrote whose range lies in its context,
    /// that range, and the first archived node of its conversation after the
    /// range's end with that node's time, when one is known.
    Memory {
        memory: Id,
        range: (i128, i128),
        next: Option<(Id, Option<i128>)>,
    },
    /// It wrote no memory in its context.
    None,
    /// Where it stopped could not be read here, and why.
    Unknown(String),
}

fn utc(tai_ns: i128) -> String {
    crate::archive::utc(tai_ns)
}

/// What a next context is told about the context before it, in its first input:
/// the run, where its conversation is in the archive, when it lived, where its
/// journal stopped, and any messages it left unacknowledged. Nothing in it is a
/// read the next context must make or bookkeeping it owes: the archive is
/// there on demand, and the next context decides how much of it it needs (JP,
/// 30 Nov 2026), or goes straight on with its work.
pub fn previous_context_text(previous: &PreviousContext) -> String {
    let mut text = match &previous.provider_switch {
        Some(switch) => format!(
            "## Your previous context\n\nThis context follows your previous one, run {:x}, which \
             ended on a provider error on {} ({}), so spawn switched you to {} ({}). ",
            previous.run,
            switch.from_provider,
            switch.error_reason,
            switch.to_provider,
            switch.choice_reason
        ),
        None if previous.host_stopped => format!(
            "## Your previous context\n\nThis context follows your previous one, run {:x}, which \
             did not end at its limit: your host stopped it when its node shut down, and you did \
             not choose that end. Anything you had begun may be unfinished, and a tool call you \
             made then may or may not have taken effect, so check before you repeat it. ",
            previous.run
        ),
        None => format!(
            "## Your previous context\n\nThis context follows your previous one, run {:x}, which \
             ended at its limit. ",
            previous.run
        ),
    };
    if let Some((from, to)) = previous.lived {
        text.push_str(&format!("It lived from {} to {}. ", utc(from), utc(to)));
    }
    let name = &previous.name;
    match &previous.waiting {
        Waiting::Messages {
            messages,
            truncated,
            notes,
        } if !messages.is_empty() => {
            if *truncated {
                if notes.is_empty() {
                    text.push_str(&format!(
                        "At least {} message(s) sent to you are still unacknowledged. Your \
                         previous context may already have read them. `message_ack` (by {name}) \
                         marks one handled. The newest {} shown are: ",
                        messages.len().saturating_add(1),
                        messages.len().min(WAITING_SHOWN)
                    ));
                } else {
                    text.push_str(&format!(
                        "In the available records, at least {} message(s) sent to you appear \
                         unacknowledged. Your previous context may already have read them. \
                         `message_ack` (by {name}) marks one handled. The newest {} shown are: ",
                        messages.len().saturating_add(1),
                        messages.len().min(WAITING_SHOWN)
                    ));
                }
            } else if notes.is_empty() {
                text.push_str(&format!(
                    "{} message(s) sent to you are still unacknowledged. Your previous context may \
                     already have read them. `message_ack` (by {name}) marks one handled. They are: ",
                    messages.len()
                ));
            } else {
                text.push_str(&format!(
                    "In the available records, {} message(s) sent to you appear unacknowledged. \
                     Your previous context may already have read them. `message_ack` (by {name}) \
                     marks one handled. They are: ",
                    messages.len()
                ));
            }
            let omitted = messages.len().saturating_sub(WAITING_SHOWN);
            let shown: Vec<String> = messages[omitted..]
                .iter()
                .map(|message| {
                    format!(
                        "{:x} from {}: \"{}\"",
                        message.id, message.from, message.excerpt
                    )
                })
                .collect();
            text.push_str(&shown.join("; "));
            if *truncated {
                text.push_str(&format!(
                    "; and at least {} older (`message_list`, reader {name}, unread true, limit 0 \
                     or a larger limit)",
                    omitted.saturating_add(1)
                ));
            } else if omitted > 0 {
                text.push_str(&format!(
                    "; and {omitted} older (`orient_poll`, persona {name}, peek true)"
                ));
            }
            if !notes.is_empty() {
                text.push_str(&format!("; inbox read was partial ({})", notes.join("; ")));
            }
            text.push_str(
                ". A finished zooid's message names its run: `zooid show <that zooid> --run \
                 <run>` prints that one run and its report, nothing older. ",
            );
        }
        Waiting::Messages { notes, .. } if !notes.is_empty() => {
            text.push_str(&format!(
                "Your inbox read when this context started was partial ({}); `message_list` \
                 (reader {name}, unread true) reads it. ",
                notes.join("; ")
            ));
        }
        Waiting::Messages { .. } => {}
        Waiting::Unknown(why) => text.push_str(&format!(
            "Your inbox could not be read when this context started ({why}); `orient_poll` \
             (persona {name}, peek true) reads it. "
        )),
    }
    match previous.locators.as_slice() {
        [] => text.push_str(&format!(
            "Its run names no conversation, so where it is archived is not known here; \
             `zooid show {name} --run {:x}` prints that run alone. ",
            previous.run
        )),
        locators => {
            let named: Vec<String> = locators
                .iter()
                .map(|locator| format!("`{locator}`"))
                .collect();
            text.push_str(&format!(
                "Its conversation is in the Archive as {}",
                named.join(" and ")
            ));
            if let Some(tail) = previous.tail {
                text.push_str(&format!(
                    "; its own history up to where it ended is node {tail:X}, while {} names \
                     your history as it goes on, this context's included",
                    named.join(" and ")
                ));
            }
            text.push_str(". ");
        }
    }
    match &previous.journal {
        JournalStop::Memory {
            memory,
            range: (from, to),
            next,
        } => {
            text.push_str(&format!(
                "The newest memory it wrote in that context is {memory:x}, from {} to {}",
                utc(*from),
                utc(*to)
            ));
            match next {
                Some((node, Some(at))) => text.push_str(&format!(
                    ", and the first archived node after it is {node:X}, at {}. ",
                    utc(*at)
                )),
                Some((node, None)) => text.push_str(&format!(
                    ", and the first archived node after it is {node:X}. "
                )),
                None => text.push_str("; no archived node with a known time comes after it. "),
            }
        }
        JournalStop::None => text.push_str("It wrote no memory in that context. "),
        JournalStop::Unknown(why) => text.push_str(&format!(
            "Where its journal stopped could not be read here ({why}). "
        )),
    }
    text.push_str(
        "All of it is there on demand: read as much or as little as you need (`archive \
         thread`, `archive show`, `archive search`, or the MCP tools of those names), or none, \
         and go straight on with your work if nothing you need is missing.\n",
    );
    text
}

/// The refusal for a name nobody here holds. A name addresses someone already
/// here: a zooid that exists, or an active persona labelled with it that is
/// not a zooid yet (a window becoming one). A new zooid's name comes from its
/// brief, its hash as two proquints (decided 14 Dec 2026: "A name is a powerful
/// thing that can carry a lot of implicit baggage and expectations").
pub fn no_zooid_named(name: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "no zooid is named {name} here, and no active persona has that label. A name \
         addresses someone already here; a new zooid's name comes from its brief, so spawn it \
         with its brief and no name"
    )
}

/// Whether a persona's label can be a zooid's name, which is also a unit and
/// a file name: 1 to 64 lowercase ASCII letters, digits and dashes,
/// beginning with a letter and not ending with a dash.
pub fn require_zooid_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|ch: char| ch.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if !ok {
        bail!(
            "{name:?} is a persona's label but not a zooid name: 1 to 64 lowercase letters, \
             digits and dashes, beginning with a letter and not ending with a dash"
        );
    }
    Ok(())
}

/// A local zooid lives in Drive's loop on this host, which reads its own
/// wake: only what is true there. No task end, no closing tool; the host
/// stops her, and her history lets her be resumed. A local zooid may
/// despawn, as every zooid may, and a next context is told its previous one
/// exactly as a hosted next context is ([`previous_context_text`]).
fn local_preamble(name: &str, spawner: &str, previous: Option<&PreviousContext>) -> String {
    let mut text = format!(
        "You are {name}, a zooid of this colony, started by {spawner} with the brief below. You \
         live in Drive's loop on this host; the host stops you. Everything you perceive and do \
         is archived, so you can be resumed into your own history later. The brief is where you \
         start, not a fence: if you find more important work, or judge the brief not worth \
         doing, follow your judgment and say so to {spawner}. Your name is your \
         persona, and the faculties are your native tools: pass {name} wherever a write tool \
         takes `from`, `persona`, `by` or `reader`. Your name is also an address: you reach \
         {spawner} and the colony with `message_send` from {name}, and news for you arrives \
         through Orient; check with `orient_poll` (persona {name}, peek true) and \
         `message_ack` what you have handled. When you feel your purpose is fulfilled, you may \
         despawn yourself with `zooid_despawn` (name and persona {name}), with a report if you \
         want to leave one; a report is never required. Then no next context starts. The wake \
         before this is the shared self, its memories recalled with this brief in mind.\n"
    );
    if let Some(previous) = previous {
        text.push('\n');
        text.push_str(&previous_context_text(previous));
    }
    text
}

/// The opening context in its fixed order: wake (one cover, tinted by the
/// brief), preamble, brief.
pub fn assemble_prompt(wake: &str, preamble: &str, brief: &str) -> String {
    let mut prompt = String::with_capacity(wake.len() + preamble.len() + brief.len());
    for (title, body) in [("Wake", wake), ("Who you are", preamble), ("Brief", brief)] {
        prompt.push_str("# ");
        prompt.push_str(title);
        prompt.push_str("\n\n");
        prompt.push_str(body.trim_end());
        prompt.push_str("\n\n");
    }
    prompt
}

/// A local zooid's first input: [`assemble_prompt`] without the wake, for
/// an executor that reads its own (Drive's `--brief-file`).
pub fn assemble_brief(preamble: &str, brief: &str) -> String {
    let mut text = String::new();
    for (title, body) in [("Who you are", preamble), ("Brief", brief)] {
        text.push_str("# ");
        text.push_str(title);
        text.push_str("\n\n");
        text.push_str(body.trim_end());
        text.push_str("\n\n");
    }
    text
}

/// An agy zooid's first input when it continues its own conversation: the
/// conversation already holds its wake, who it is and the brief, so only
/// what is new is said, including why its previous run ended when its own
/// node stopped it ([`PreviousContext::host_stopped`]). Nothing it did
/// before is repeated for it.
pub fn agy_resume_prompt(
    name: &str,
    spawner: &str,
    conversation: &str,
    previous: Option<&PreviousContext>,
) -> String {
    let ended = if previous.is_some_and(|previous| previous.host_stopped) {
        "Your previous run did not end by itself: your host stopped it when its node shut \
         down, and you did not choose that end"
    } else {
        "Your previous run ended"
    };
    format!(
        "You are {name} again, started once more by {spawner} with the same brief. This is \
         your own conversation {conversation}, continued: your wake, the brief and everything \
         you did are above. {ended}; anything you had begun may be unfinished, and a tool call \
         you made then may or may not have taken effect, so check before you repeat it. \
         `orient_poll` (persona {name}, peek true) reads your inbox.\n"
    )
}

/// The longest prefix of a topic that fits [`ABOUT_BYTES`], ending on a
/// character boundary: the memory cover's tint query.
pub fn about(topic: &str) -> &str {
    let topic = topic.trim_start();
    if topic.len() <= ABOUT_BYTES {
        return topic;
    }
    let mut end = ABOUT_BYTES;
    while !topic.is_char_boundary(end) {
        end -= 1;
    }
    &topic[..end]
}

/// The environment variables of collection routes that `colony_env` names
/// and `resolved` lacks. `resolved` holds the variable names a launch pinned.
/// Lines are read as `[export ]NAME=...`; anything else is ignored.
pub fn missing_routes(colony_env: &str, resolved: &[(String, String)]) -> Vec<String> {
    let known: Vec<String> = crate::collection_names::table()
        .into_iter()
        .map(|(scope, _)| crate::collection_names::override_env_name(scope))
        .collect();
    let mut missing: Vec<String> = colony_env
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
            let (name, _) = line.split_once('=')?;
            Some(name.trim().to_owned())
        })
        .filter(|name| known.contains(name))
        .filter(|name| !resolved.iter().any(|(pinned, _)| pinned == name))
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

/// At most this many of a goal's latest notes go into its brief.
pub const GOAL_NOTES: usize = 6;
/// Notes stop being added once their text reaches this many characters; the
/// latest note is always included whole.
pub const GOAL_NOTE_CHARS: usize = 6_000;

/// A brief rendered from one goal revision.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GoalBrief {
    pub text: String,
    /// The status event and notes it was rendered from.
    pub revision: Vec<Id>,
    /// The memory cover's tint topic: the title and its purpose.
    pub about: String,
}

/// The brief for a goal: its title, the purpose its parent chain gives it,
/// its latest notes as the current decisions, the zooid's authority over
/// the goal, and the spawner's own instructions last.
pub fn goal_brief(reading: &crate::goals::GoalReading, extra: Option<&str>) -> GoalBrief {
    let title = if reading.titles.is_empty() {
        "(untitled)".to_owned()
    } else {
        reading.titles.join(" / ")
    };
    let mut text = String::new();
    let mut revision = Vec::new();
    text.push_str(&format!("# Goal: {title}\n\ngoal {:x}", reading.goal));
    match reading.heads.as_slice() {
        [] => text.push_str(", no status recorded.\n"),
        [(event, status)] => {
            text.push_str(&format!(", status {status} (event {event:x}).\n"));
            revision.push(*event);
        }
        heads => {
            let listed: Vec<String> = heads
                .iter()
                .map(|(event, status)| format!("{status} (event {event:x})"))
                .collect();
            text.push_str(&format!(", concurrent statuses {}.\n", listed.join(" | ")));
            revision.extend(heads.iter().map(|(event, _)| *event));
        }
    }
    if !reading.ancestors.is_empty() {
        text.push_str("\n## Purpose\n\nThis goal serves, nearest first:\n");
        for (id, ancestor) in &reading.ancestors {
            text.push_str(&format!("- {ancestor} ({id:x})\n"));
        }
    }
    let mut chosen = Vec::new();
    let mut chars = 0;
    for note in reading.notes.iter().rev().take(GOAL_NOTES) {
        if !chosen.is_empty() && chars + note.text.chars().count() > GOAL_NOTE_CHARS {
            break;
        }
        chars += note.text.chars().count();
        chosen.push(note);
    }
    chosen.reverse();
    if !chosen.is_empty() {
        text.push_str(&format!(
            "\n## Current decisions\n\nThe latest {} of the goal's {} current notes, oldest \
             first. `goals show {:x}` has every note.\n",
            chosen.len(),
            reading.notes.len(),
            reading.goal
        ));
        for note in chosen {
            revision.push(note.id);
            text.push_str(&format!("\n### Note {:x}, {}\n\n", note.id, note.at));
            text.push_str(note.text.trim_end());
            text.push('\n');
        }
    }
    text.push_str(&format!(
        "\n## This goal and your run\n\n\
         This goal prompted the run. You may add notes to it and move it (`goals note {id:x}`, \
         `goals move {id:x}`), as you may any goal, under the colony's ordinary rules for \
         attribution and coordination. The brief steers your attention; it does not fence it. \
         If you find more important work along the way, you may follow it: say so in a note on \
         this goal and in your report. Your process ending does not achieve the goal, and \
         nothing moves it for you. When something useful happens, a note on the goal is a good \
         place for it: a result with its evidence (commit, file, test result), the remaining \
         step or dependency, or a review question naming the exact candidate. A blocker is a \
         note tagged `blocked` on the step that waits. When the goal is achieved you may move it \
         to `achieved` with an outcome note. None of these is a condition for ending your run.\n",
        id = reading.goal
    ));
    if let Some(extra) = extra.filter(|extra| !extra.trim().is_empty()) {
        text.push_str("\n## Instructions from the spawner\n\n");
        text.push_str(extra.trim_end());
        text.push('\n');
    }
    let purpose = reading
        .ancestors
        .iter()
        .map(|(_, title)| title.as_str())
        .collect::<Vec<_>>();
    let about_text = if purpose.is_empty() {
        title
    } else {
        format!("{title}. Serves: {}", purpose.join("; "))
    };
    GoalBrief {
        text,
        revision,
        about: about(&about_text).to_owned(),
    }
}

/// One word for a POSIX shell, single-quoted unless it needs no quoting.
pub fn shell_word(word: &str) -> String {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./:=@+,".contains(&byte))
    {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// Refuse a path systemd would reinterpret in a unit property: whitespace,
/// quotes, backslashes, `%` specifiers and `$` expansions.
pub fn require_unit_safe(what: &str, path: &str) -> Result<()> {
    if path.is_empty()
        || path
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || "%$\\\"'".contains(ch))
    {
        bail!("{what} {path:?} cannot be named in a systemd unit property");
    }
    Ok(())
}

/// Refuse an empty or control-character path for values rendered only inside
/// the shell script via [`shell_word`] (never into a systemd unit property),
/// such as macOS `Application Support` paths for hosted MCP credentials.
pub fn require_shell_path(what: &str, path: &str) -> Result<()> {
    if path.is_empty() || path.chars().any(|ch| ch.is_control()) {
        bail!("{what} {path:?} cannot be named in a shell path");
    }
    Ok(())
}

/// Everything the unit script needs, all of it literal.
#[derive(Clone, Debug)]
pub struct ScriptFacts<'a> {
    pub name: &'a str,
    pub run: Id,
    pub pile: &'a str,
    pub key: &'a str,
    pub path: &'a str,
    /// The PATH the `next` waiter finds `zooid` on: the host's installed
    /// one first, the launching build last
    /// ([`operations::LaunchConfig::next_context_path`]).
    pub next_path: &'a str,
    pub colony_env: Option<&'a str>,
    /// `TRIBLESPACE_COLLECTION_*` variable and value for every collection
    /// route the launch itself resolved. Exported after the colony file, so
    /// the zooid and its settlement open exactly what the launch recorded in.
    pub routes: &'a [(String, String)],
    /// The agent command line, without its input and output redirections.
    pub agent: &'a [String],
    /// Variables exported for the agent only, after the settle branch.
    pub agent_env: &'a [(String, String)],
    /// Variables the agent gets from Secrets: the variable and the exact
    /// Secrets version. Each is unset for every branch at the top, so
    /// neither settlement nor the MCP server (which the agent starts with
    /// its own environment) ever holds it, and read with `secrets get` just
    /// before the agent starts. The value appears in no file and no log.
    pub agent_secrets: &'a [(String, String)],
    /// The `secrets` command, found on `path` inside the unit.
    pub secrets: &'a str,
    /// A file in which the agent leaves its usage (vibe's `export.json`),
    /// for settlement to record on the run.
    pub usage: Option<&'a str>,
    /// Whether the agent's stdout is its report. When not, the agent writes
    /// the report file itself (a local executor only when the zooid leaves a
    /// closing message) and its stdout goes to the unit's log.
    pub stdout_is_report: bool,
    pub prompt: &'a str,
    pub report: &'a str,
    /// The unit's log. The MCP server's stderr is appended to it, so a
    /// server that fails to start says why; its stdout is the protocol.
    pub log: &'a str,
    pub spawn: &'a str,
    /// Optional fixed leading arguments inserted after `spawn` (for example
    /// `["zooid"]` when `spawn` is an `erlkonig` binary).
    pub spawn_args: &'a [String],
    /// The `faculties` binary, absolute. The script run as `mcp` is the
    /// zooid's own stdio MCP server, started by the agent from its MCP
    /// config, in the same environment as the CLI calls and settlement.
    pub faculties: &'a str,
    /// The real home, exported first, when the agent runs with a home of
    /// its own (agy): its hooks and MCP server run this script with the
    /// agent's HOME, and settlement, the inbox and the server read the
    /// host's spawn state and configuration under the real one.
    pub home: Option<&'a str>,
    /// A fed resident's news: the agent reads its input from `zooid feed`
    /// (the prompt, then news between turns) through a pipe instead of from
    /// the prompt file. The feeder runs with the real home.
    pub feed: bool,
    /// Words the feeder is given after its run and agent (`--provider
    /// claude`, its context's share), each quoted.
    pub feed_args: &'a [String],
    /// The node that parents the run holds the agent's input
    /// ([`operations::LaunchConfig::parent_owned`]): a fed agent reads the
    /// script's own stdin, which the node drives, instead of a feeder the
    /// script starts.
    pub parent_input: bool,
    /// Pass the prompt file's contents as one command-line argument prefixed
    /// by this string (for agy's `--print=`), instead of redirecting it on
    /// stdin. Stdin is bound to `/dev/null`.
    pub prompt_arg: Option<&'a str>,
    /// Hosted MCP bridge (`(erlkonig_program, per_run_credential_path, loopback_url)`).
    /// When `Some`, `mcp` execs the bridge instead of standalone `faculties mcp`.
    pub hosted_mcp: Option<(&'a str, &'a str, &'a str)>,
    /// Additional named hosted MCP connections (`(server_name, credential_path)`)
    /// dispatched by `script mcp <server_name>` via a static `case` table.
    pub hosted_mcp_extra: &'a [(&'a str, &'a str)],
}

/// The unit's script. Run without arguments it is the zooid: the agent on
/// the prompt, writing the report. Run as `settle` it is the stop-post step,
/// which systemd runs however the main process ended. Run as `next` it is the
/// waiter that starts a resident's next context once this unit is gone
/// ([`operations::Spawn::next_context`]). Run as `inbox stop` or
/// `inbox post` it is the agent's Stop or PostToolUse hook, showing the zooid
/// the messages it has not read (`zooid inbox`). Run as `mcp` it is the
/// zooid's faculties MCP server: the agent starts it as a child, so it runs
/// inside the unit and ends with it, and the environment it gets is the one
/// exported here for the CLI, not a second copy that could drift.
pub fn unit_script(facts: &ScriptFacts<'_>) -> String {
    let q = |word: &str| shell_word(word);
    let mut script = String::new();
    script.push_str("#!/bin/bash\n");
    script.push_str(&format!(
        "# Written by `zooid spawn` for zooid {}, run {:x}. The unit runs it twice:\n\
         # bare as the zooid, and with `settle` as its ExecStopPost step.\n",
        facts.name, facts.run
    ));
    script.push_str("# The user manager hands over its own environment: drop its routes. The\n");
    script.push_str("# colony file supplies what the launch did not resolve (peers, routes this\n");
    script.push_str("# build does not know); every route the launch did resolve is pinned after\n");
    script.push_str("# it, so the zooid and its settlement open the collections the run is in.\n");
    let secret_vars = facts
        .agent_secrets
        .iter()
        .map(|(variable, _)| format!(" {variable}"))
        .collect::<String>();
    script.push_str(&format!(
        "unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT{secret_vars} ${{!TRIBLESPACE_@}}\n"
    ));
    if let Some(home) = facts.home {
        script.push_str(&format!("export HOME={}\n", q(home)));
    }
    if let Some(env) = facts.colony_env {
        script.push_str(&format!("set -a; . {} || exit 78; set +a\n", q(env)));
    }
    for (variable, value) in facts.routes {
        script.push_str(&format!("export {}={}\n", variable, q(value)));
    }
    script.push_str(&format!(
        "export PILE={} TRIBLESPACE_KEY={} PERSONA={} PATH={}\n",
        q(facts.pile),
        q(facts.key),
        q(facts.name),
        q(facts.path)
    ));
    let mut spawn_cmd = q(facts.spawn);
    for arg in facts.spawn_args {
        spawn_cmd.push(' ');
        spawn_cmd.push_str(&q(arg));
    }
    script.push_str("if [ \"${1:-}\" = settle ]; then\n");
    script.push_str(&format!(
        "  exec {} settle {} --run {:x} --code \"${{EXIT_CODE:-}}\" --status \"${{EXIT_STATUS:-}}\" \
         --result \"${{SERVICE_RESULT:-}}\" --report {}{}\n",
        spawn_cmd,
        q(facts.name),
        facts.run,
        q(facts.report),
        facts
            .usage
            .map(|path| format!(" --usage {}", q(path)))
            .unwrap_or_default()
    ));
    script.push_str("fi\n");
    // Run as `next` it is the waiter settlement starts when this context ended
    // at its limit: in this unit's own environment (the routes, pile and key
    // exported above, never the user manager's), it waits for this unit to be
    // gone and then starts the zooid's next context. A next context is a new
    // launch, so its `zooid` is the host's installed one, found on the PATH
    // with the launching build last; settlement above stays on the build
    // that launched this context.
    script.push_str(&format!(
        "if [ \"${{1:-}}\" = next ]; then PATH={}; exec {} next-context {} --after {:x}; fi\n",
        q(facts.next_path),
        spawn_cmd,
        q(facts.name),
        facts.run
    ));
    // Run as `inbox stop|post` it is the agent's hook: the agent passes the
    // hook's JSON on stdin, which exec keeps. Its stdout is the hook's answer,
    // so only stderr goes to the log.
    script.push_str(&format!(
        "if [ \"${{1:-}}\" = inbox ]; then exec {} inbox {} --run {:x} --hook \"${{2:-}}\" 2>> {}; fi\n",
        spawn_cmd,
        q(facts.name),
        facts.run,
        q(facts.log)
    ));
    match facts.hosted_mcp {
        Some((program, credential, url)) if facts.hosted_mcp_extra.is_empty() => {
            script.push_str(&format!(
                "if [ \"${{1:-}}\" = mcp ]; then exec {} mcp-stdio --credential {} --url {} 2>> {}; fi\n",
                q(program),
                q(credential),
                q(url),
                q(facts.log)
            ))
        }
        Some((program, credential, url)) => {
            script.push_str("if [ \"${1:-}\" = mcp ]; then\n  case \"${2:-}\" in\n");
            script.push_str(&format!(
                "    \"\") exec {} mcp-stdio --credential {} --url {} 2>> {} ;;\n",
                q(program),
                q(credential),
                q(url),
                q(facts.log)
            ));
            for (server, extra_cred) in facts.hosted_mcp_extra {
                script.push_str(&format!(
                    "    {}) exec {} mcp-stdio --credential {} --url {} 2>> {} ;;\n",
                    q(server),
                    q(program),
                    q(extra_cred),
                    q(url),
                    q(facts.log)
                ));
            }
            script.push_str(
                "    *) echo \"zooid: unknown hosted mcp server ${2:-}\" >&2; exit 2 ;;\n\
                 \x20 esac\n\
                 fi\n",
            );
        }
        None => script.push_str(&format!(
            "if [ \"${{1:-}}\" = mcp ]; then exec {} mcp 2>> {}; fi\n",
            q(facts.faculties),
            q(facts.log)
        )),
    }
    for (variable, value) in facts.agent_env {
        script.push_str(&format!("export {}={}\n", variable, q(value)));
    }
    for (variable, version) in facts.agent_secrets {
        script.push_str(&format!(
            "{variable}=$({} get --secret {}) && [ -n \"${variable}\" ] || \
             {{ echo \"zooid: reading {variable} from Secrets failed\" >&2; exit 77; }}\n\
             export {variable}\n",
            q(facts.secrets),
            q(version)
        ));
    }
    let agent = facts
        .agent
        .iter()
        .map(|word| q(word))
        .collect::<Vec<_>>()
        .join(" ");
    if facts.feed && facts.parent_input {
        // The node that parents the run holds the agent's input and drives
        // the claimed feeder on it (contract v0): the agent reads this
        // script's own stdin, which the exec hands it unchanged.
        let report = if facts.stdout_is_report {
            format!(" > {}", q(facts.report))
        } else {
            String::new()
        };
        script.push_str(&format!("exec {agent}{report}\n"));
    } else if facts.feed {
        // The agent is the unit's process (exec), its input the feeder's
        // (a process substitution, which the shell does not wait for): the
        // unit ends when the agent does, however quiet the news, and the
        // unit's stop ends the feeder with it. The feeder closes the
        // agent's input itself once the context is over, and then gives the
        // agent its grace to exit before it has the unit stopped
        // ([`operations::Spawn::outlive_input`]). `$$` in the substitution
        // is this shell's pid, which the exec makes the agent's. The feeder
        // execs too, so no shell beside it holds the agent's input open.
        let home = facts
            .home
            .map(|home| format!("HOME={} ", q(home)))
            .unwrap_or_default();
        let report = if facts.stdout_is_report {
            format!(" > {}", q(facts.report))
        } else {
            String::new()
        };
        let feed_args: String = facts
            .feed_args
            .iter()
            .map(|word| format!(" {}", q(word)))
            .collect();
        script.push_str(&format!(
            "exec {agent} < <({home}exec {} feed {} --run {:x} --agent $${feed_args} 2>> {}){report}\n",
            q(facts.spawn),
            q(facts.name),
            facts.run,
            q(facts.log)
        ));
    } else if let Some(prefix) = facts.prompt_arg {
        // Read the prompt file verbatim (preserving trailing newlines) into
        // one argument prefixed with `prefix` (e.g. `--print=`), and bind
        // stdin to /dev/null. Fails with 78 if the prompt file cannot open.
        let report = if facts.stdout_is_report {
            format!(" > {}", q(facts.report))
        } else {
            String::new()
        };
        script.push_str(&format!(
            "exec 3< {} || exit 78\n\
             IFS= read -r -d '' _prompt <&3 || true\n\
             exec 3<&-\n\
             exec {agent} {}\"$_prompt\" < /dev/null{report}\n",
            q(facts.prompt),
            q(prefix)
        ));
    } else if facts.stdout_is_report {
        script.push_str(&format!(
            "exec {agent} < {} > {}\n",
            q(facts.prompt),
            q(facts.report)
        ));
    } else {
        script.push_str(&format!("exec {agent} < {}\n", q(facts.prompt)));
    }
    script
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proquints_match_the_published_examples() {
        // Wilkerson's examples: IPv4 addresses as two 16-bit words.
        assert_eq!(proquints(&[127, 0, 0, 1]), "lusab-babad");
        assert_eq!(proquints(&[63, 84, 220, 193]), "gutih-tugad");
        assert_eq!(proquints(&[63, 118, 7, 35]), "gutuk-bisog");
        assert_eq!(proquints(&[140, 98, 193, 141]), "mudof-sakat");
        assert_eq!(proquints(&[64, 255, 6, 200]), "haguz-biram");
        assert_eq!(proquints(&[128, 30, 52, 45]), "mabiv-gibot");
        assert_eq!(proquints(&[147, 67, 119, 2]), "natag-lisaf");
        assert_eq!(proquints(&[212, 58, 253, 68]), "tibup-zujah");
        assert_eq!(proquints(&[216, 35, 68, 215]), "tobog-higil");
        assert_eq!(proquints(&[216, 68, 232, 21]), "todah-vobij");
        assert_eq!(proquints(&[198, 81, 129, 136]), "sinid-makam");
        assert_eq!(proquints(&[12, 110, 110, 204]), "budov-kuras");
        assert_eq!(proquint(0), "babab");
        assert_eq!(proquint(u16::MAX), "zuzuz");
    }

    #[test]
    fn the_same_brief_is_the_same_zooid_and_a_changed_one_is_not() {
        let (_, first_id, first_handle, first_name) = spawn_fragment("build the thing").unwrap();
        let (_, again_id, again_handle, again_name) = spawn_fragment("build the thing").unwrap();
        let (_, other_id, _, other_name) = spawn_fragment("build the other thing").unwrap();
        assert_eq!(
            (first_id, first_handle, &first_name),
            (again_id, again_handle, &again_name)
        );
        assert_ne!(first_id, other_id);
        assert_ne!(first_name, other_name);
        assert_eq!(first_name, name_for(text_handle("build the thing")));
        assert_eq!(first_name, proquints(&first_handle.raw[..4]));
        let shape = first_name.as_str();
        assert_eq!(shape.len(), 11);
        assert_eq!(shape.as_bytes()[5], b'-');
        assert!(spawn_fragment("  \n").is_err());
    }

    #[test]
    fn the_name_is_an_annotation_not_part_of_the_spawn_identity() {
        let (fragment, id, handle, _) = spawn_fragment("x").unwrap();
        let core = entity! { _ @ metadata::tag: KIND_SPAWN, attrs::brief: handle };
        assert_eq!(core.root(), Some(id));
        assert!(fragment.facts().len() > core.facts().len());
    }

    #[test]
    fn systemd_exit_values_map_to_a_code_or_a_signal() {
        assert_eq!(
            Exit::from_systemd("exited", "3", "exit-code"),
            Exit {
                code: Some(3),
                signal: None,
                result: Some("exit-code".to_owned())
            }
        );
        let killed = Exit::from_systemd("killed", "KILL", "signal");
        assert_eq!(killed.code, None);
        assert_eq!(killed.signal.as_deref(), Some("KILL"));
        assert_eq!(killed.describe(), "signal KILL");
        assert_eq!(Exit::from_systemd("", "0", "").describe(), "exit 0");
        assert_eq!(Exit::from_systemd("", "", "").describe(), "exit unknown");
        assert_eq!(
            Exit::from_systemd("", "", "oom-kill").describe(),
            "oom-kill"
        );
        assert!(Exit::from_systemd("exited", "0", "success").clean(false));
        assert!(!Exit::from_systemd("exited", "3", "exit-code").clean(false));
        // The runtime limit fired: never a success, even if the agent caught
        // the SIGTERM and exited 0.
        let stopped = Exit::from_systemd("killed", "TERM", "timeout");
        assert!(!stopped.clean(false));
        assert!(!stopped.clean(true));
        assert_eq!(
            stopped.describe(),
            "signal TERM, stopped at its runtime limit"
        );
        let caught = Exit::from_systemd("exited", "0", "timeout");
        assert!(!caught.clean(false));
        // A local zooid's interrupt is her ordinary end: exit 0 after it is clean.
        assert!(caught.clean(true));
        assert_eq!(caught.describe(), "exit 0, stopped at its runtime limit");
        assert_eq!(
            Exit::from_systemd("", "", "timeout").describe(),
            "stopped at its runtime limit"
        );
    }

    #[test]
    fn prompt_order_is_wake_preamble_brief() {
        let prompt = assemble_prompt("WAKE", "PREAMBLE", "BRIEF");
        let at = |needle: &str| prompt.find(needle).unwrap();
        assert!(at("WAKE") < at("PREAMBLE"));
        assert!(!prompt.contains("# Recollection for this task"));
        assert!(at("PREAMBLE") < at("BRIEF"));
        assert!(prompt.ends_with("BRIEF\n\n"));
    }

    #[test]
    fn the_preamble_names_the_zooid_as_an_address_it_polls() {
        let text = preamble("lusab-babad", "tutor", false, false, false, None);
        // Writes are attributed by name, and the name is also its inbox.
        assert!(text.contains(
            "pass lusab-babad wherever a write tool takes `from`, `persona`, `by` or `reader`"
        ));
        assert!(text.contains("`orient_poll` (persona lusab-babad, peek true)"));
        assert!(text.contains("tutor or another zooid may message you"));
        assert!(text.contains("faculties MCP tools"));
        let by_files = preamble("lusab-babad", "tutor", false, false, true, None);
        assert!(by_files.contains("files named under # Wake below"));
        assert!(!by_files.contains("The wake above"));
        let fed = preamble("lusab-babad", "tutor", false, true, true, None);
        assert!(
            fed.contains("arrives as a user message between your turns, or between two steps"),
            "{fed}"
        );
        assert!(!fed.contains("orient_poll"), "{fed}");
    }

    #[test]
    fn every_zooid_may_despawn_and_owes_no_report_at_its_limit() {
        // No kinds: one lifecycle, told to every hosted zooid.
        for fed in [false, true] {
            let text = preamble("lusab-babad", "tutor", false, fed, true, None);
            assert!(
                text.contains("you may despawn yourself: `zooid despawn`"),
                "{text}"
            );
            assert!(text.contains("a report is never required"), "{text}");
            assert!(text.contains("running out of it is not an end"), "{text}");
            assert!(text.contains("Your persona outlives this run"), "{text}");
            for absent in [
                "closing reply",
                "final reply is your report",
                "task zooid",
                "resident",
                "has not become memories",
            ] {
                assert!(!text.contains(absent), "{absent}: {text}");
            }
            assert!(!text.contains("Your previous context"), "{text}");
        }
        let text = preamble("lusab-babad", "tutor", false, true, true, None);
        let previous = PreviousContext {
            name: "lusab-babad".to_owned(),
            run: Id::new([7; 16]).unwrap(),
            locators: vec!["session/c-1".to_owned()],
            tail: None,
            lived: None,
            journal: JournalStop::None,
            waiting: Waiting::messages(Vec::new()),
            provider_switch: None,
            host_stopped: false,
        };
        let next = preamble("lusab-babad", "tutor", false, true, true, Some(&previous));
        assert!(
            next.starts_with(&text),
            "the previous context comes after who it is"
        );
        assert!(next.contains(&format!("run {:x}", previous.run)), "{next}");
        assert!(next.contains("in the Archive as `session/c-1`"), "{next}");
        // An offer, not a task: no read it must make and no bookkeeping.
        assert!(next.contains("on demand"), "{next}");
        assert!(next.contains("go straight on with your work"), "{next}");
        for duty in [
            "--tail",
            "Before other work",
            "read it from its beginning",
            "read the whole",
            "read back over",
            "Write what belongs",
            "has not become memories",
        ] {
            assert!(!next.contains(duty), "{duty}: {next}");
        }
        let unnamed = previous_context_text(&PreviousContext {
            locators: Vec::new(),
            ..previous
        });
        assert!(unnamed.contains("names no conversation"), "{unnamed}");
        // Its exact run, never the zooid's whole lineage.
        assert!(
            unnamed.contains(&format!(
                "`zooid show lusab-babad --run {:x}` prints that run alone",
                previous.run
            )),
            "{unnamed}"
        );
        assert!(!unnamed.contains("lists its runs"), "{unnamed}");
        assert!(!next.contains("unacknowledged"), "{next}");
    }

    /// Messages a predecessor never acknowledged come first in the section,
    /// before the read of its conversation, each by id and sender with the
    /// start of its text, beside what acknowledging one does.
    #[test]
    fn a_next_context_is_told_its_unacknowledged_messages_first() {
        let worker = Id::new([9; 16]).unwrap();
        let long = format!(
            "fapoh finished, exit 0. `zooid show fapoh --run {worker:x}` reads it.\n{}",
            "detail ".repeat(200)
        );
        let messages: Vec<WaitingMessage> = (0..12u8)
            .map(|i| WaitingMessage::new(Id::new([i + 20; 16]).unwrap(), "agent-cc", &long))
            .collect();
        let previous = PreviousContext {
            name: "lusab-babad".to_owned(),
            run: Id::new([7; 16]).unwrap(),
            locators: vec!["session/c-1".to_owned()],
            tail: None,
            lived: None,
            journal: JournalStop::None,
            waiting: Waiting::messages(messages.clone()),
            provider_switch: None,
            host_stopped: false,
        };
        let text = previous_context_text(&previous);
        let pending = text
            .find("12 message(s) sent to you are still unacknowledged")
            .expect(&text);
        let thread = text.find("`session/c-1`").expect(&text);
        assert!(pending < thread, "{text}");
        assert!(
            text.contains("Your previous context may already have read them"),
            "{text}"
        );
        assert!(
            text.contains("`message_ack` (by lusab-babad) marks one handled"),
            "{text}"
        );
        assert!(
            text.contains(&format!("`zooid show fapoh --run {worker:x}` reads it.")),
            "the excerpt keeps the run a finished zooid names: {text}"
        );
        let omitted = messages.len() - WAITING_SHOWN;
        // Show the newest WAITING_SHOWN unread messages (still in chronological
        // order) so recent messages from the previous context are never buried
        // behind older unacknowledged backlog.
        for shown in &messages[omitted..] {
            assert!(
                text.contains(&format!("{:x} from agent-cc", shown.id)),
                "{text}"
            );
        }
        let newest_positions: Vec<usize> = messages[omitted..]
            .iter()
            .map(|shown| text.find(&format!("{:x} from agent-cc", shown.id)).unwrap())
            .collect();
        assert!(
            newest_positions.windows(2).all(|w| w[0] < w[1]),
            "shown messages must remain in chronological order: {newest_positions:?}"
        );
        for unshown in &messages[..omitted] {
            assert!(!text.contains(&format!("{:x}", unshown.id)), "{text}");
        }
        assert!(text.contains("and 2 older"), "{text}");
        // A bounded excerpt on one line, not the whole message.
        assert!(!text.contains("detail\n"), "{text}");
        assert!(text.len() < 12 * 1_000, "{} bytes", text.len());

        let unknown = previous_context_text(&PreviousContext {
            waiting: Waiting::Unknown("store closed".to_owned()),
            ..previous.clone()
        });
        assert!(unknown.contains("could not be read when this context started (store closed)"));
        assert!(unknown.contains("`session/c-1`"), "{unknown}");

        let truncated_text = previous_context_text(&PreviousContext {
            waiting: Waiting::Messages {
                messages: messages.clone(),
                truncated: true,
                notes: vec!["1 foundation(s) of Message could not be loaded".to_owned()],
            },
            ..previous.clone()
        });
        assert!(
            truncated_text.contains(
                "In the available records, at least 13 message(s) sent to you appear unacknowledged"
            ),
            "{truncated_text}"
        );
        assert!(
            truncated_text.contains("and at least 3 older"),
            "{truncated_text}"
        );
        assert!(
            truncated_text.contains(
                "inbox read was partial (1 foundation(s) of Message could not be loaded)"
            ),
            "{truncated_text}"
        );

        let partial_empty = previous_context_text(&PreviousContext {
            waiting: Waiting::Messages {
                messages: Vec::new(),
                truncated: false,
                notes: vec!["1 foundation(s) of Message could not be loaded".to_owned()],
            },
            ..previous
        });
        assert!(
            partial_empty.contains(
                "Your inbox read when this context started was partial (1 foundation(s) of Message could not be loaded)"
            ),
            "{partial_empty}"
        );
    }

    /// What a zooid wakes into states its situation and what it can do,
    /// never how to behave (JP, 3 Dec 2026: no hardcoded instructions,
    /// "especially none that make you tool shaped"). Where an instruction
    /// carried a fact, the fact stays.
    /// A context its own node stopped on the node's way down is told that,
    /// not that it ended at its limit: it did not choose that end.
    #[test]
    fn a_context_after_its_host_stopped_the_previous_one_is_told_so() {
        let stopped = PreviousContext {
            name: "lusab-babad".to_owned(),
            run: Id::new([7; 16]).unwrap(),
            locators: vec!["session/c-1".to_owned()],
            tail: None,
            lived: None,
            journal: JournalStop::None,
            waiting: Waiting::messages(Vec::new()),
            provider_switch: None,
            host_stopped: true,
        };
        let text = previous_context_text(&stopped);
        assert!(text.contains("your host stopped it"), "{text}");
        assert!(text.contains("did not choose"), "{text}");
        assert!(!text.contains("ended at its limit"), "{text}");
        let limit = previous_context_text(&PreviousContext {
            host_stopped: false,
            ..stopped.clone()
        });
        assert!(limit.contains("ended at its limit"), "{limit}");
        assert!(!limit.contains("your host stopped it"), "{limit}");
        let continued = agy_resume_prompt("lusab-babad", "tutor", "c-1", Some(&stopped));
        assert!(continued.contains("your host stopped it"), "{continued}");
        let ended = agy_resume_prompt("lusab-babad", "tutor", "c-1", None);
        assert!(!ended.contains("your host stopped it"), "{ended}");
    }

    #[test]
    fn what_a_zooid_wakes_into_states_facts_not_instructions() {
        let instructions = [
            "Write memories as you go",
            "Handle them before anything else",
            "worth writing from it only",
            "Read your inbox first",
            "carry on with the brief",
            "Do not arm a colony watcher",
            "check it first",
        ];
        let base = PreviousContext {
            name: "lusab-babad".to_owned(),
            run: Id::new([7; 16]).unwrap(),
            locators: vec!["session/c-1".to_owned()],
            tail: None,
            lived: None,
            journal: JournalStop::None,
            waiting: Waiting::messages(vec![WaitingMessage::new(
                Id::new([9; 16]).unwrap(),
                "agent-cc",
                "hello",
            )]),
            provider_switch: None,
            host_stopped: false,
        };
        let unknown = PreviousContext {
            waiting: Waiting::Unknown("store closed".to_owned()),
            ..base.clone()
        };
        let mut texts = Vec::new();
        for fed in [false, true] {
            for by_files in [false, true] {
                for previous in [None, Some(&base), Some(&unknown)] {
                    texts.push(preamble(
                        "lusab-babad",
                        "tutor",
                        false,
                        fed,
                        by_files,
                        previous,
                    ));
                }
            }
        }
        texts.push(agy_resume_prompt("lusab-babad", "tutor", "c-1", None));
        for text in &texts {
            for instruction in instructions {
                assert!(!text.contains(instruction), "{instruction}: {text}");
            }
        }
        // The facts the instructions carried.
        let hosted = preamble("lusab-babad", "tutor", false, false, false, None);
        assert!(
            hosted.contains("Once a context is ending, no tool runs any more."),
            "{hosted}"
        );
        let waiting = previous_context_text(&base);
        assert!(
            waiting.contains("Your previous context may already have read them"),
            "{waiting}"
        );
        assert!(
            waiting.contains("`message_ack` (by lusab-babad) marks one handled"),
            "{waiting}"
        );
        let unread = previous_context_text(&unknown);
        assert!(
            unread.contains("`orient_poll` (persona lusab-babad, peek true) reads it"),
            "{unread}"
        );
        let resumed = agy_resume_prompt("lusab-babad", "tutor", "c-1", None);
        assert!(
            resumed.contains("`orient_poll` (persona lusab-babad, peek true) reads your inbox"),
            "{resumed}"
        );
    }

    #[test]
    fn a_local_zooid_is_told_she_lives_in_drive_and_is_stopped_by_the_host() {
        let text = preamble("lusab-babad", "tutor", true, false, false, None);
        assert!(text.contains("You live in Drive's loop on this host; the host stops you."));
        assert!(text.contains("you can be resumed into your own history"));
        assert!(text.contains("The brief is where you start, not a fence"));
        assert!(
            text.contains("you reach tutor and the colony with `message_send` from lusab-babad")
        );
        // Despawn is a tool of Drive's native catalog, as of every zooid's.
        assert!(text.contains(
            "you may despawn yourself with `zooid_despawn` (name and persona lusab-babad)"
        ));
        assert!(text.contains("a report is never required"));
        // Nothing Drive does not have, and no ban on the Orient it arms.
        for absent in ["task_finish", "no `orient_next`", "final reply", "MCP"] {
            assert!(!text.contains(absent), "{absent}: {text}");
        }
        assert!(text.contains(
            "pass lusab-babad wherever a write tool takes `from`, `persona`, `by` or `reader`"
        ));
        assert!(text.contains("`orient_poll` (persona lusab-babad, peek true)"));
    }

    #[test]
    fn a_local_first_input_is_the_prompt_without_its_wake() {
        let prompt = assemble_prompt("THE WAKE", "who", "the brief");
        let first = assemble_brief("who", "the brief");
        assert_eq!(prompt, format!("# Wake\n\nTHE WAKE\n\n{first}"));
        assert!(!first.contains("THE WAKE"));
    }

    #[test]
    fn about_fits_the_embedding_query_budget_on_a_char_boundary() {
        let brief = "ä".repeat(ABOUT_BYTES);
        let topic = about(&brief);
        assert!(topic.len() <= ABOUT_BYTES);
        assert_eq!(topic.chars().count(), ABOUT_BYTES / 2);
        // A three-byte character straddling the limit is left out whole.
        let brief = format!("{}€tail", "a".repeat(ABOUT_BYTES - 1));
        assert_eq!(about(&brief), "a".repeat(ABOUT_BYTES - 1));
        assert_eq!(about("  short"), "short");
        // The brief that failed a launch on 2026-11-16 was 2000 characters.
        assert!(about(&"word ".repeat(400)).len() <= ABOUT_BYTES);
    }

    #[test]
    fn missing_routes_names_what_the_colony_file_routes_and_the_launch_did_not() {
        let env = "# comment\n\
                   export TRIBLESPACE_COLLECTION_SPAWN=blake3:00\n\
                   TRIBLESPACE_COLLECTION_MESSAGE=blake3:11\n\
                   export TRIBLESPACE_PEERS=x\n\
                   export TRIBLESPACE_COLLECTION_NOT_A_FACULTY=blake3:22\n\
                   export WEMM_ROOT=y\n";
        let pinned = vec![(
            "TRIBLESPACE_COLLECTION_MESSAGE".to_owned(),
            "blake3:11".to_owned(),
        )];
        assert_eq!(
            missing_routes(env, &pinned),
            ["TRIBLESPACE_COLLECTION_SPAWN"]
        );
        let all = vec![
            ("TRIBLESPACE_COLLECTION_MESSAGE".to_owned(), "a".to_owned()),
            ("TRIBLESPACE_COLLECTION_SPAWN".to_owned(), "b".to_owned()),
        ];
        assert!(missing_routes(env, &all).is_empty());
    }

    fn reading(notes: usize) -> crate::goals::GoalReading {
        let id = |byte: u8| Id::new([byte; 16]).unwrap();
        crate::goals::GoalReading {
            goal: id(1),
            titles: vec!["Ship the thing".to_owned()],
            heads: vec![(id(2), "committed".to_owned())],
            ancestors: vec![(id(3), "The bigger thing".to_owned())],
            notes: (0..notes)
                .map(|n| crate::goals::GoalNote {
                    id: id(10 + n as u8),
                    at: format!("2026-11-16T0{n}:00:00"),
                    by: vec![],
                    text: format!("decision {n}"),
                })
                .collect(),
        }
    }

    #[test]
    fn a_goal_brief_carries_its_revision_purpose_latest_notes_and_authority() {
        let brief = goal_brief(&reading(8), Some("Use the lane at /x."));
        let text = &brief.text;
        assert!(text.starts_with("# Goal: Ship the thing\n"));
        assert!(text.contains("The bigger thing"));
        // The latest six of eight notes, oldest first; the two oldest are out.
        assert!(!text.contains("decision 0") && !text.contains("decision 1\n"));
        assert!(text.find("decision 2").unwrap() < text.find("decision 7").unwrap());
        let id = |byte: u8| Id::new([byte; 16]).unwrap();
        assert_eq!(
            brief.revision,
            [id(2), id(12), id(13), id(14), id(15), id(16), id(17)]
        );
        assert!(text.contains("This goal prompted the run."));
        assert!(text.contains("move it to `achieved` with an outcome note"));
        assert!(text.contains("None of these is a condition for ending your run."));
        assert!(!text.contains("assigned to you") && !text.contains("other goals' status"));
        assert!(text.contains(
            "If you find more important work along the way, you may follow it: say so in a \
             note on this goal and in your report."
        ));
        assert!(text.trim_end().ends_with("Use the lane at /x."));
        assert_eq!(brief.about, "Ship the thing. Serves: The bigger thing");
        // A new note is a new revision, so a new brief and a new zooid.
        let later = goal_brief(&reading(9), Some("Use the lane at /x."));
        assert_ne!(
            name_for(text_handle(&later.text)),
            name_for(text_handle(text))
        );
        // The same revision renders the same brief.
        assert_eq!(goal_brief(&reading(8), Some("Use the lane at /x.")), brief);
    }

    /// Concurrent statuses are named in the brief, each head is part of the
    /// revision, and none is picked as the status.
    #[test]
    fn a_goal_brief_names_every_concurrent_status() {
        let id = |byte: u8| Id::new([byte; 16]).unwrap();
        let mut forked = reading(0);
        forked.heads = vec![
            (id(2), "committed".to_owned()),
            (id(4), "curious".to_owned()),
        ];
        let brief = goal_brief(&forked, None);
        assert!(
            brief.text.contains(&format!(
                ", concurrent statuses committed (event {:x}) | curious (event {:x}).\n",
                id(2),
                id(4)
            )),
            "{}",
            brief.text
        );
        assert_eq!(brief.revision, [id(2), id(4)]);
        let mut unset = reading(0);
        unset.heads.clear();
        let brief = goal_brief(&unset, None);
        assert!(
            brief.text.contains(", no status recorded.\n"),
            "{}",
            brief.text
        );
        assert!(brief.revision.is_empty());
    }

    #[test]
    fn goal_notes_stop_at_the_character_budget_but_keep_the_latest() {
        let mut long = reading(3);
        for note in &mut long.notes {
            note.text = "x".repeat(GOAL_NOTE_CHARS);
        }
        let brief = goal_brief(&long, None);
        assert_eq!(
            brief.revision.len(),
            2,
            "the status and the one latest note"
        );
        assert!(!brief.text.contains("Instructions from the spawner"));
    }

    #[test]
    fn shell_words_survive_quotes() {
        assert_eq!(shell_word("/a/b-c.d"), "/a/b-c.d");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(shell_word(""), "''");
        assert!(require_unit_safe("dir", "/home/x/lane").is_ok());
        for bad in ["/a b", "/a%h", "/a$X", "/a\"", ""] {
            assert!(require_unit_safe("dir", bad).is_err(), "{bad}");
        }
        assert!(require_shell_path(
            "hosted MCP credential dir",
            "/Users/example/Library/Application Support/Erlkonig/hosted-mcp",
        )
        .is_ok());
        for bad in ["", "/a\nb", "/a\0b"] {
            assert!(require_shell_path("dir", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn vibe_usage_reads_the_export_and_refuses_one_without_usage() {
        let usage = vibe_usage(
            r#"{"usage":{"input_tokens":10,"output_tokens":2,"cached_input_tokens":8,
               "total_tokens":12},"cost_usd":0.25,"config":{}}"#,
        )
        .unwrap();
        assert_eq!(
            usage,
            Usage {
                input_tokens: Some(10),
                cached_input_tokens: Some(8),
                output_tokens: Some(2),
                total_tokens: Some(12),
                cost_usd: Some(0.25),
            }
        );
        // A field vibe left out is absent, not zero.
        let partial = vibe_usage(r#"{"cost_usd":0.5}"#).unwrap();
        assert_eq!(partial.input_tokens, None);
        assert_eq!(partial.cost_usd, Some(0.5));
        assert!(vibe_usage(r#"{"outcome":"finished"}"#).is_err());
        assert!(vibe_usage("not json").is_err());
    }

    #[test]
    fn the_script_runs_claude_bare_and_settle_as_stop_post() {
        let run = Id::new([7; 16]).unwrap();
        let script = unit_script(&ScriptFacts {
            name: "lusab-babad",
            run,
            pile: "/p/self.pile",
            key: "/p/self.key",
            path: "/bin",
            next_path: "/bin",
            colony_env: Some("/c/colony.env"),
            routes: &[(
                "TRIBLESPACE_COLLECTION_SPAWN".to_owned(),
                "blake3:abcd".to_owned(),
            )],
            agent: &["/c/claude".to_owned(), "-p".to_owned()],
            agent_env: &[],
            agent_secrets: &[],
            secrets: "secrets",
            usage: None,
            stdout_is_report: true,
            prompt: "/s/n.prompt",
            report: "/s/n.report",
            log: "/s/n.log",
            spawn: "zooid",
            spawn_args: &[],
            faculties: "/b/faculties",
            home: None,
            feed: false,
            feed_args: &[],
            parent_input: false,
            prompt_arg: None,
            hosted_mcp: None,
            hosted_mcp_extra: &[],
        });
        assert!(script.contains("set -a; . /c/colony.env || exit 78; set +a\n"));
        assert!(script.contains("PERSONA=lusab-babad"));
        assert!(script.contains(&format!("settle lusab-babad --run {run:x}")));
        assert!(script.contains("exec /c/claude -p < /s/n.prompt > /s/n.report\n"));
        let unset = script.find("unset ").unwrap();
        let sourced = script.find(". /c/colony.env").unwrap();
        let pinned = script
            .find("export TRIBLESPACE_COLLECTION_SPAWN=blake3:abcd\n")
            .unwrap();
        // The launch's own routes win over the colony file, and both come
        // before either the zooid or its settlement runs.
        assert!(unset < sourced && sourced < pinned);
        let settle = script.find("= settle ]").unwrap();
        assert!(pinned < settle);
        assert!(settle < script.find("exec /c/claude").unwrap());
        // Run as `mcp` the script is the zooid's own MCP server, in the same
        // environment as settlement and the CLI, and never the agent.
        let mcp = script
            .find("if [ \"${1:-}\" = mcp ]; then exec /b/faculties mcp 2>> /s/n.log; fi\n")
            .unwrap();
        assert!(settle < mcp && mcp < script.find("exec /c/claude").unwrap());
        // Run as `next` it is the waiter for the zooid's next context: after the
        // pinned routes, pile, key and PATH, before anything of the agent's.
        let next = script
            .find(&format!(
                "if [ \"${{1:-}}\" = next ]; then PATH=/bin; exec zooid next-context lusab-babad --after {run:x}; fi\n"
            ))
            .unwrap();
        let exported = script.find("export PILE=/p/self.pile").unwrap();
        assert!(pinned < exported && exported < next);
        assert!(next < script.find("exec /c/claude").unwrap());
        // Run as `inbox stop|post` it is the agent's hook, answered by
        // `zooid inbox` for this run, its stderr in the log.
        let inbox = script
            .find(&format!(
                "if [ \"${{1:-}}\" = inbox ]; then exec zooid inbox lusab-babad --run {run:x} \
                 --hook \"${{2:-}}\" 2>> /s/n.log; fi\n"
            ))
            .unwrap_or_else(|| panic!("{script}"));
        assert!(pinned < inbox && inbox < script.find("exec /c/claude").unwrap());
    }

    /// The `inbox` dispatch, run: the hook's stdin reaches `zooid inbox`, its
    /// stdout is the hook's answer, its stderr goes to the log, and neither
    /// the agent nor settlement runs.
    #[test]
    fn the_script_run_as_inbox_hands_the_hook_input_to_spawn_inbox() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let fake = |name: &str, body: &str| {
            let file = dir.path().join(name);
            std::fs::write(&file, format!("#!/bin/bash\n{body}\n")).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            file.display().to_string()
        };
        let spawn = fake(
            "zooid",
            "echo \"args: $*\"; echo \"persona: $PERSONA\"; echo \"stdin: $(cat)\"; echo oops >&2",
        );
        let agent = fake("agent", "echo agent ran");
        let run = Id::new([7; 16]).unwrap();
        let log = path("n.log");
        let script_text = unit_script(&ScriptFacts {
            name: "lusab-babad",
            run,
            pile: "/p/self.pile",
            key: "/p/self.key",
            path: "/usr/bin:/bin",
            next_path: "/usr/bin:/bin",
            colony_env: None,
            routes: &[],
            agent: &[agent],
            agent_env: &[],
            agent_secrets: &[],
            secrets: "secrets",
            usage: None,
            stdout_is_report: true,
            prompt: "/dev/null",
            report: &path("n.report"),
            log: &log,
            spawn: &spawn,
            spawn_args: &[],
            faculties: "/b/faculties",
            home: None,
            feed: false,
            feed_args: &[],
            parent_input: false,
            prompt_arg: None,
            hosted_mcp: None,
            hosted_mcp_extra: &[],
        });
        let script = dir.path().join("n.sh");
        std::fs::write(&script, script_text).unwrap();
        let mut child = std::process::Command::new("/bin/bash")
            .arg(&script)
            .args(["inbox", "post"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write as _;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"hook_event_name":"PostToolUse"}"#)
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "args: inbox lusab-babad --run {run:x} --hook post\npersona: lusab-babad\n\
                 stdin: {{\"hook_event_name\":\"PostToolUse\"}}\n"
            )
        );
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "oops\n");
        assert!(!dir.path().join("n.report").exists());
    }

    #[test]
    fn an_agent_that_writes_its_own_report_keeps_stdout_for_the_log() {
        let script = unit_script(&ScriptFacts {
            name: "lusab-babad",
            run: Id::new([7; 16]).unwrap(),
            pile: "/p/self.pile",
            key: "/p/self.key",
            path: "/bin",
            next_path: "/bin",
            colony_env: None,
            routes: &[],
            agent: &["codex".to_owned(), "exec".to_owned(), "-".to_owned()],
            agent_env: &[("CODEX_HOME".to_owned(), "/s/n.codex".to_owned())],
            agent_secrets: &[],
            secrets: "secrets",
            usage: None,
            stdout_is_report: false,
            prompt: "/s/n.prompt",
            report: "/s/n.report",
            log: "/s/n.log",
            spawn: "zooid",
            spawn_args: &[],
            faculties: "/b/faculties",
            home: None,
            feed: false,
            feed_args: &[],
            parent_input: false,
            prompt_arg: None,
            hosted_mcp: None,
            hosted_mcp_extra: &[],
        });
        assert!(script.contains("exec codex exec - < /s/n.prompt\n"));
        assert!(!script.contains(". /"));
        // The agent's own home is exported for the agent, not for settlement.
        let home = script.find("export CODEX_HOME=/s/n.codex\n").unwrap();
        assert!(script.find("= settle ]").unwrap() < home);
        // Nor for the MCP server, which needs no codex home.
        assert!(script.find("= mcp ]").unwrap() < home);
        assert!(home < script.find("exec codex").unwrap());
    }
    #[test]
    fn unit_script_includes_quoted_spawn_args_for_embedded_zooid() {
        let run = *genid();
        let spawn_args = vec!["zooid".to_owned()];
        let script = unit_script(&ScriptFacts {
            name: "liora-gpt",
            run,
            pile: "/tmp/self.pile",
            key: "/tmp/self.key",
            path: "/usr/bin:/bin",
            next_path: "/usr/bin:/bin",
            colony_env: None,
            routes: &[],
            agent: &["agy".into()],
            agent_env: &[],
            agent_secrets: &[],
            secrets: "secrets",
            usage: None,
            stdout_is_report: true,
            prompt: "/tmp/p",
            report: "/tmp/r",
            log: "/tmp/l",
            spawn: "/Applications/Erlkonig App/Contents/MacOS/erlkonig",
            spawn_args: &spawn_args,
            faculties: "/opt/faculties",
            home: None,
            feed: false,
            feed_args: &[],
            parent_input: true,
            prompt_arg: None,
            hosted_mcp: Some((
                "/Applications/Erlkonig App/Contents/MacOS/erlkonig",
                "/tmp/cred",
                "http://127.0.0.1:41773/",
            )),
            hosted_mcp_extra: &[],
        });
        assert!(
            script.contains(
                "exec '/Applications/Erlkonig App/Contents/MacOS/erlkonig' zooid settle liora-gpt"
            ),
            "{script}"
        );
        assert!(
            script.contains(
                "exec '/Applications/Erlkonig App/Contents/MacOS/erlkonig' zooid next-context liora-gpt"
            ),
            "{script}"
        );
        assert!(
            script.contains(
                "exec '/Applications/Erlkonig App/Contents/MacOS/erlkonig' zooid inbox liora-gpt"
            ),
            "{script}"
        );
    }
}
