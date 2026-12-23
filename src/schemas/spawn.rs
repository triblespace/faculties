//! Spawn schema: task zooids started from a brief, and each launch of one.
//!
//! A spawn IS its brief. Its intrinsic identity is the kind tag and the brief
//! handle, so relaunching an identical brief names the same spawn and a
//! changed brief names a new one. Its name (the first 32 bits
//! of the brief handle as two proquints) is an annotation on that entity: a
//! convenience for people and for Relations, never a key anything validates.
//!
//! A run is one launch of a spawn. Its intrinsic identity is the spawn it
//! launched and its start time; everything else a launch knows (the unit,
//! the working directory, the effort, the persona it ran as, who spawned it,
//! the rendered prompt) annotates the run, and settlement later adds the end
//! time, the exit and the report to the same run. Two launches of one brief
//! are two runs, so their exits never mix.
//!
//! A declaration says where and how a zooid lives: on one host, on any host,
//! or at rest. Its intrinsic core is the zooid, that place, the model it
//! binds when it binds one, and the declarations it follows; the reason, the
//! persona, labels and times annotate it. It asks nothing of anyone and
//! nothing answers it: a zooid exists either way, and a run that makes a
//! declaration true names it. A later declaration follows the earlier ones
//! its writer saw, so the ones nothing follows are what the zooid declares
//! now, and two of them are two declarations, never a choice.
//!
//! An occurrence is one due turn of a standing zooid: a schedule (a timer)
//! submits one per logical slot, and the run that realises it names it. It
//! is how a zooid that already stands gets a new context each day without a
//! second declaration.
//!
//! Requests and outcomes are past vocabulary. A host-addressed queue wrote
//! them from 2026-11-17 until it was removed on 2026-11-24: a request asked
//! one host to run a zooid, and outcomes recorded what that host did about
//! it. Nothing writes them any more and nothing answers one; `zooid show`
//! reads them as the zooid's history.
//!
//! Times reuse `metadata::started_at` and `metadata::finished_at`; the
//! spawner reuses the shared author relation `archive::author`.
//!
//! Every id below was minted with `trible genid` on 2026-11-16, unless its
//! documentation names a later day. Attributes use
//! the explicit-anchor form, so each value encoding participates in identity.

use triblespace::macros::id_hex;
use triblespace::prelude::*;

/// Stable extrinsic scope of the Spawn collection, named `spawn`.
///
/// Minted with `trible genid` on 2026-11-16:
/// `1570DEB13AA10F1631E66D937A731C55`.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("1570DEB13AA10F1631E66D937A731C55");

/// Rights are explicit even when the declaration requests no collections.
pub const TAG_SCOPED: Id = id_hex!("10CFBA40318ABD11EC8F0E0C0EBEFB15");

/// Kind marker of a spawn (one brief).
///
/// Minted with `trible genid` on 2026-11-16:
/// `8F02DF7BB6C50FF3F3BC5024329B4932`.
pub const KIND_SPAWN: Id = id_hex!("8F02DF7BB6C50FF3F3BC5024329B4932");

/// Kind marker of a run (one launch of a spawn).
///
/// Minted with `trible genid` on 2026-11-16:
/// `A44B774609F22742FEE22457D8268CFE`.
pub const KIND_RUN: Id = id_hex!("A44B774609F22742FEE22457D8268CFE");

/// Kind marker of a run request: a record that asked one host to start a run
/// of a zooid there. Past vocabulary: nothing writes it any more.
///
/// Minted with `trible genid` on 2026-11-17:
/// `C19ED05A4C53CDA5645CE2D8897B6119`.
pub const KIND_REQUEST: Id = id_hex!("C19ED05A4C53CDA5645CE2D8897B6119");

/// Kind marker of an outcome: what a host observed and did about one
/// request. Its intrinsic core is the request and the outcome kind, so the
/// same outcome recorded again is the same entity. Past vocabulary: nothing
/// writes it, or any outcome kind below, any more.
///
/// Minted with `trible genid` on 2026-11-17:
/// `BB838A2D0051B0C5EDD7264AA79A9E27`.
pub const KIND_OUTCOME: Id = id_hex!("BB838A2D0051B0C5EDD7264AA79A9E27");

/// Outcome: the host admitted the request and was starting its run.
/// Minted with `trible genid` on 2026-11-17.
pub const OUTCOME_ACCEPTED: Id = id_hex!("DF057A01A2C09442B42BEBB61960C4DD");
/// Outcome: the request's unit was running. Minted 2026-11-17.
pub const OUTCOME_RUNNING: Id = id_hex!("2EB86EBD334839E3CE5AE52120D935B1");
/// Outcome: the host would not run the request; the reason says why.
/// Minted 2026-11-17.
pub const OUTCOME_REFUSED: Id = id_hex!("E11BF1D92608F66308A21E7FCB07B65B");
/// Outcome: the request's run ended and settlement recorded the end. A
/// process exit is not goal completion; this says only that the task's run was
/// over. Minted 2026-11-17.
pub const OUTCOME_TERMINAL: Id = id_hex!("A23987DE98AE18530D7CC04A2E78B432");

/// Tag of a resident run: its persona outlives it. Settlement never retires
/// it, and a launch refuses only while the zooid's unit runs, not while its
/// persona is live; `zooid despawn` is the durable stop.
///
/// Minted with `trible genid` on 2026-11-26:
/// `19F3B0C6CB649C6EBB17C9D3517700C3`.
pub const TAG_RESIDENT_RUN: Id = id_hex!("19F3B0C6CB649C6EBB17C9D3517700C3");

/// Tag of a resident run whose context ended by itself: agy's result carried
/// the context hook's fixed marker or agy's own report that the context was
/// full, the run exited (no signal), and its own part of the transcript
/// showed the context over (summarised or full; before 5 Dec 2026, past the
/// forecast limit). Written only by settlement, and read only by
/// `ended_clean`, which counts such a run as a clean end of its context
/// whatever its exit number.
///
/// Minted with `trible genid` on 2026-11-29:
/// `E94708BFD665E0BE05542D0F93727815`.
pub const TAG_LIMIT_ENDED_RUN: Id = id_hex!("E94708BFD665E0BE05542D0F93727815");

/// Tag of a hosted run whose provider ended it with a provider-level error
/// (quota/rate limit, login/auth expired, or service unavailable), distinct
/// from a context limit ([`TAG_LIMIT_ENDED_RUN`]) and from a task-level crash.
/// Written only by settlement; read by `next_context_due` to roll the zooid's
/// next context onto another eligible provider.
///
/// Minted with `trible genid` on 2026-12-09:
/// `66A55BA6CA04269F8526CEB0E34E8CF8`.
pub const TAG_PROVIDER_ERROR_RUN: Id = id_hex!("66A55BA6CA04269F8526CEB0E34E8CF8");

/// Tag of an agy run whose provider summarised its conversation: settlement
/// found agy's CHECKPOINT record in the run's own part of its transcript, or
/// a model call that read less context than the call before it
/// (`agy::ContextFill::compacted`). A summary ends a context (JP, 30 Nov and
/// 5 Dec 2026), so `reached_its_limit` counts it: the next context starts by
/// itself. It records what the
/// transcript showed, not why the run ended: read it with the run's exit and
/// [`TAG_LIMIT_ENDED_RUN`]. Written only by settlement.
///
/// Minted with `trible genid` on 2026-11-30:
/// `BB2B440593ED250B24048DB483CA1F39`.
pub const TAG_COMPACTED_RUN: Id = id_hex!("BB2B440593ED250B24048DB483CA1F39");

/// Tag of an agy run whose context agy reported full, or could not compact:
/// settlement found agy's own error saying so in the run's own part of its
/// transcript (an `ERROR_MESSAGE` not from the model) or in its result
/// (`agy::reports_context_full`). Like [`TAG_COMPACTED_RUN`], it ends the
/// context, and `reached_its_limit` counts it. No such error had been seen
/// on sky when it was minted; the texts are agy 1.5.24's own. Written only
/// by settlement.
///
/// Minted with `trible genid` on 2026-12-05:
/// `FD408C05B074EFE92967DC564EB5AFA7`.
pub const TAG_CONTEXT_FULL_RUN: Id = id_hex!("FD408C05B074EFE92967DC564EB5AFA7");

/// Tag of a fed run whose agent did not exit after its feeder closed its
/// input at the context limit, so the feeder asked for its unit to be
/// stopped. Written only by the feeder, before it asks: settlement reads it
/// however fast the stop ends the agent. Such an end is clean only when
/// settlement recorded the context past its limit (`reached_its_limit`):
/// then the stop only ended a process that could do nothing more, as in
/// runs 8118a74c and e90ba275 (3 Dec 2026), where the hook had ended the
/// turn and a background task kept agy waiting. Run e790ebeb (1 to 3 Dec
/// 2026) spun for 40 hours instead of exiting; the stop bounds that.
///
/// Minted with `trible genid` on 2026-12-03:
/// `AF0350A01A22B52AB2E492E5443F186F`.
pub const TAG_STOPPED_UNEXITED_RUN: Id = id_hex!("AF0350A01A22B52AB2E492E5443F186F");

/// Tag of an agy run whose own part of its transcript shows its
/// context-limit hook ending a turn: the PreInvocation hook's terminate,
/// written by agy as a `SYSTEM_SDK` `ERROR_MESSAGE` step whose error begins
/// with the hook's marker (`agy::turn_evidence`). Evidence of what happened
/// in the conversation, not of how the process ended: agy's result is read
/// for that ([`TAG_LIMIT_ENDED_RUN`]). Written only by settlement.
///
/// Minted with `trible genid` on 2026-12-03:
/// `2FED7A9BA185ED5208C6DE7FE8BCA98C`.
pub const TAG_HOOK_ENDED_TURN_RUN: Id = id_hex!("2FED7A9BA185ED5208C6DE7FE8BCA98C");

/// Tag of an agy run whose own part of its transcript shows a background
/// task it started that had not reported back by the transcript's end
/// (`agy::turn_evidence`): agy does not exit while one runs. Read beside
/// [`TAG_STOPPED_UNEXITED_RUN`], it says why the agent outlived its input.
/// Written only by settlement.
///
/// Minted with `trible genid` on 2026-12-03:
/// `F752048ADB05F5064CEF345198C74347`.
pub const TAG_TASK_UNFINISHED_RUN: Id = id_hex!("F752048ADB05F5064CEF345198C74347");

/// Tag on a run whose process a node parents (contract v0, goal fd6af1f2):
/// the node holds its input, reaps it and finishes it by its run id. Written
/// with the run's record, before any process exists, together with the
/// node's host ([`attrs::host`] on the run). An unfinished run with this tag
/// blocks every other launch of its zooid until the node finishes it.
///
/// Minted with `trible genid` on 2026-12-05:
/// `7F6AC47E1F9B066AC6E0DD294C44A773`.
pub const TAG_PARENT_OWNED_RUN: Id = id_hex!("7F6AC47E1F9B066AC6E0DD294C44A773");

/// Tag on a node-parented run that its own node stopped on the node's way
/// down (an owner shutdown), written by that node before it asks the child to
/// end ([`crate::spawn::Spawn::parent_stopped`]). The zooid did not choose
/// that end, so its context comes back with the node
/// (`NextContextCause::HostStopped`), whatever exit the stop left: an idle
/// agent whose input closes exits 0, one past the grace is signalled, and an
/// owner killed mid-shutdown leaves the run lost. Never written for a stop
/// that follows a declaration (rest, despawn, a move), for the zooid's own
/// end or for an OOM kill. A lost run without it says nothing about who
/// stopped it, and stays without a successor.
///
/// Minted with `trible genid` on 2026-12-12:
/// `BCCDDB0D0BD4E4BC88E357FE6723E315`.
pub const TAG_PARENT_STOPPED_RUN: Id = id_hex!("BCCDDB0D0BD4E4BC88E357FE6723E315");

/// Tag of a declaration that is a despawn: the zooid at rest by its own
/// word, or its spawner's, saying its purpose is fulfilled. An annotation
/// beside the place at rest, outside the declaration's identity core; the
/// declaration's `report` annotation is the optional report.
///
/// Minted with `trible genid` on 2026-11-29:
/// `C8070539C436F2D7952D44DB244ADAA7`.
pub const TAG_DESPAWN: Id = id_hex!("C8070539C436F2D7952D44DB244ADAA7");

/// Kind marker of a brief revision: a named zooid's brief, recorded after
/// its first. Its intrinsic core is the zooid, the brief and the revisions it
/// follows; who recorded it, when and why annotate it. The zooid's first
/// brief stays its identity core; the newest head is its brief now
/// ([`crate::spawn::rebrief`]).
///
/// Minted with `trible genid` on 2026-11-30:
/// `22B86FB7D8D1342060A5763791C0EDCF`.
pub const KIND_BRIEF: Id = id_hex!("22B86FB7D8D1342060A5763791C0EDCF");

/// Kind marker of an occurrence: one due turn of a standing zooid, asking
/// for a new context of it. A schedule that owns the zooid's turns (a timer)
/// submits one per logical slot. Its intrinsic core is the kind, the zooid
/// and the slot, so submitting the same slot again names the same occurrence,
/// and the next slot names a new one. The declaration it was submitted under,
/// a host-local working directory with the host it belongs to, who submitted
/// it and when annotate it. Nothing answers it: a run that realises it names
/// it ([`spawn::occurrence`]), and its end is that run's settlement. It is
/// not the past run request ([`KIND_REQUEST`]): that asked one host for a run
/// at a time, and its core held the time it was asked.
///
/// Minted with `trible genid` on 2026-12-01:
/// `DBDECB78E00C485E6844851521CF5979`.
pub const KIND_OCCURRENCE: Id = id_hex!("DBDECB78E00C485E6844851521CF5979");

/// Kind marker of a declaration of where and how a zooid lives.
///
/// Minted with `trible genid` on 2026-11-24:
/// `A7F535F42DC69D7A690B4BD84C0525D9`.
pub const KIND_DECLARATION: Id = id_hex!("A7F535F42DC69D7A690B4BD84C0525D9");
/// A standing declaration whose hosted contexts end after one turn. In the declaration core.
pub const TAG_SCHEDULED: Id = id_hex!("1E17DFC0A51CB8D0EEBB460E17C171BC");
/// A rule-created listener whose claimed news is limited to addressed messages.
pub const TAG_ADDRESSED_ONLY: Id = id_hex!("86E72061664019BFB4D0E9F6AE764EAB");
/// Place of a declaration: any host. Minted 2026-11-24.
pub const PLACE_ANY_HOST: Id = id_hex!("92D2A583D862BA9028E1E3141C12DC8B");
/// Place of a declaration: none, the zooid rests. Minted 2026-11-24.
pub const PLACE_AT_REST: Id = id_hex!("7483109A3C1B3560B686D8C1499DCA34");

pub mod spawn {
    use super::*;

    attributes! {
        /// The stable business event responsible for a demand message or its realised placement.
        "E104A3B019B82D2261D263FC4ADBAA18" as demand_event: inlineencodings::GenId;

        /// The brief, verbatim: the spawn's identity core and its first
        /// prompt. On a brief revision ([`super::KIND_BRIEF`]), the brief it
        /// records, in its core. On a run, the brief that run started from
        /// (from 2026-11-30): an annotation.
        "49833E5EB9DE7F828EB81CA8072AF599" as brief: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The zooid's name, e.g. `lusab-babad`. Annotation only.
        "B0AF09047B9A884057D1D97DD445A638" as name: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The spawn a run launched.
        "CDC9578C8CA31789C5EA5EBDD7897A35" as of: inlineencodings::GenId;
        /// The Relations persona the run's zooid acted as.
        "2BCEF6826BC5474FCE933A22DB55ACE5" as persona: inlineencodings::GenId;
        /// The systemd user unit the run was started in.
        "11B1B5FFE49B3131764DF6F64A3B5E0A" as unit: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The directory the zooid started in, on the spawning host. On an
        /// occurrence (from 2026-12-01), the host-local directory its context
        /// begins in, valid only on the occurrence's [`host`].
        "94D1C5DA8C9B004162DBB2D8B0FDDF76" as workdir: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The Claude effort level the run was started with. On a declaration
        /// (from 2026-12-01), the effort asked for, in its core.
        "D819F708F4213FA6188A80F778C33C78" as effort: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The run's prompt file, byte for byte: the opening context (wake,
        /// tail, preamble, brief), which claude, codex, vibe and agy read as
        /// their first input. A fresh agy resident context that reads its wake by
        /// tools is given who it is, the brief and the list of the wake's
        /// parts, and that is what is recorded; the wake itself is [`wake`].
        /// A local executor is given its wake-free brief instead, so its
        /// prompt is the context assembled for it, not its first input.
        "9E76A94B167864C6C61D1FA7B5369FF2" as prompt: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The wake a context was given to read by tools, as its parts hold it,
        /// joined byte for byte. Whether it was read is the conversation's to
        /// say. Minted with `trible genid` on 2026-11-26.
        "46B7582C68FD1FC81AADD283AC6695EA" as wake: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The main process's exit code, when it exited rather than being killed.
        "CEBA41649EE59E5026D9C77A9D043846" as exit_code: inlineencodings::U256BE;
        /// systemd's verdict on the unit (`success`, `exit-code`, `signal`,
        /// `oom-kill`, `timeout`, ...), exactly as it reported it.
        "05D4D795629D5F72AAC6205C62320DDD" as result: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The signal that ended the main process, when one did (`KILL`, `TERM`, ...).
        "17CFAFF638D79C65700F04D24EE60411" as signal: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The zooid's final reply: claude's stdout, the last reply of a resident
        /// context. On a despawn declaration, the optional report it gave.
        "B7536194BBE4B9F40322AE7DB2107528" as report: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The message settlement sent the spawner, once it was sent. A run
        /// that has one is not messaged again by a repeated settlement.
        /// Minted 2026-11-16.
        "3DAD42A1E496E14BC3DE946F835C0144" as message: inlineencodings::GenId;
        /// Why a settlement step failed (messaging the spawner, retiring the
        /// persona). The persona stays live while messaging has not succeeded.
        /// Minted 2026-11-16.
        "77A6F5D7FEFB8A3E81816D9405C73AC3" as settle_failure: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Why the run's recollection is not tinted by its topic: the topic
        /// query failed and the untinted memory tail was used instead.
        /// Minted 2026-11-16.
        "B5BD0429EB1C43D6F4135BA6BEECF09D" as untinted: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The optional semantic scorer failed and the worker used its lexical cue.
        /// The value describes the failure. Minted with `trible genid` on 2026-11-24.
        "41333785A26BD7647F89E83BE1979357" as lexical_fallback: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The directory of the `zooid` build that launched the run, when it put
        /// itself first on the zooid's PATH (a release generation's `bin`, or a
        /// lane's target): which build a run, its settlement and the next
        /// context's waiter ran, readable without reconstructing it. An
        /// annotation. Minted with `trible genid` on 2026-12-03.
        "228DB6EC16072C7BA72CF1C3BBCDC087" as launched_by: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The Compass goal a spawn's brief was rendered from (`zooid goal`).
        /// Minted 2026-11-16.
        "FD3241C45361C64F87ED5A597F772BFF" as goal: inlineencodings::GenId;
        /// A Compass note or status event the brief was rendered from: with
        /// [`goal`], the exact goal revision. Minted 2026-11-16.
        "06295B697E2572E5FBEF9EC4C6A51EA1" as goal_revision: inlineencodings::GenId;
        /// The colony a zooid's name was taken from: the Relations group
        /// marked with [`crate::schemas::relations::KIND_COLONY`] that held
        /// its spawner, or the origin colony of the zooid that spawned it.
        /// Recorded once, when the name is chosen; a child spawned by this
        /// zooid inherits it. It grants no membership and no authority.
        /// Minted with `trible genid` on 2026-11-21.
        "B0F4A5704A5D30365828287F93D41B9C" as origin_colony: inlineencodings::GenId;
        /// The Compass note the zooid added to its goal when the run launched.
        /// Minted 2026-11-16.
        "719C02B24197877361926DEA741AE59C" as goal_note: inlineencodings::GenId;
        /// Which agent ran the zooid (`claude`, `codex`). Never part of the name.
        /// On a declaration (from 2026-12-01), the provider asked for (`auto`
        /// included), in its core: the realising host supplies the login.
        /// Minted 2026-11-16.
        "793766C6AE1354A9EBD0036458FD06D2" as provider: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Why that provider was chosen: the quota readings that decided an
        /// `auto` choice, or that it was asked for. Minted 2026-11-16.
        "055AE3D781937D52DAA5E9EF2E1B3770" as provider_reason: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Concise provider-level error recorded at settlement when a hosted
        /// provider ended the run on quota, auth, or outage
        /// ([`super::TAG_PROVIDER_ERROR_RUN`]). Minted with `trible genid` on
        /// 2026-12-09.
        "4DF9428244F77819E3722C16A2A9AB0F" as provider_error: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The model the agent was told to use (`claude --model`, `codex -m`).
        /// On a declaration, a label to show: a wish, never what binds a
        /// model ([`model_spec`]). Minted 2026-11-17.
        "8D412C29A201ABB6CD57E13790038526" as model: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Why the run names no [`model`]: none was configured for its
        /// provider, so the agent chose its own default. Minted 2026-11-17.
        "2FC5D6F2A0327CC8A9EB4918F74BF65D" as model_unset: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The zooid a declaration or a brief revision speaks about, or a past request asked to
        /// run. Requests and outcomes are past vocabulary: of every
        /// attribute below that speaks of one, nothing writes that use any
        /// more. Minted 2026-11-17.
        "5AB17149BAD55FC21BAC6EC5393E767A" as zooid: inlineencodings::GenId;
        /// The node key of the one host a declaration places its zooid on, or
        /// a past request was addressed to, as custody and the network name
        /// peers. Minted 2026-11-17.
        "ECE6C8630D9BCEB5615FFE89FFB411F2" as host: inlineencodings::ED25519PublicKey;
        /// A readable name for that host (`sky`). Annotation only:
        /// the host is its key. Minted 2026-11-17.
        "7A3D448311C0572AB22E74C5F87FA7BC" as host_label: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The run a request continued, when it was a move. Minted 2026-11-17.
        "95FB4132EA689E333A81FD35CAB47CF8" as previous: inlineencodings::GenId;
        /// Text to deliver once, after the brief, in the prompt of the run that
        /// served a request. Minted 2026-11-17.
        "0775A8E50E6CFAC1091331B441D1A354" as handoff: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The request a run served, or an outcome is about. Minted 2026-11-17.
        "AC8D99BE158EBBE0D88236E01D1ABBFB" as request: inlineencodings::GenId;
        /// The archived node a local run's zooid continued its history from
        /// (Drive's `--native-resume`), as the launch found it in the archive.
        /// Absent when the zooid had no history there. Minted 2026-11-22.
        "D253320ACDE8B68B6CD46D0E98F95222" as resumes: inlineencodings::GenId;
        /// Which outcome an outcome entity is (`OUTCOME_*`). Minted 2026-11-17.
        "8BE0475206CD7D95B03FE7D1EB27609A" as outcome: inlineencodings::GenId;
        /// Why, in words: why a declaration was made, why a host refused a
        /// past request, or what it observed beside an outcome. Minted
        /// 2026-11-17.
        "3C4380BFBC6A0149F6F62618FF1E3CC8" as reason: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The run an outcome refers to. Minted 2026-11-17.
        "3AE1B0C884653F349C65776191733A1E" as outcome_run: inlineencodings::GenId;
        /// Input tokens the provider served from its prefix cache, out of
        /// the run's input tokens (`imagine::input_tokens`). Recorded at
        /// settlement for runs whose agent reports usage (`mistral`).
        /// Minted with `trible genid` on 2026-11-17.
        "DF911DB9B6BB40BECDA671498382774F" as cached_input_tokens: inlineencodings::U256BE;
        /// What the run cost in US dollars, as its agent estimated it from
        /// the prices in the run's own configuration: an estimate, not the
        /// provider's bill. Recorded at settlement (`mistral`, from vibe's
        /// `export.json`). Minted with `trible genid` on 2026-11-17.
        "26501A21D1CA70A5C8ADE843317A9D22" as cost_usd: inlineencodings::F64;
        /// The share of the worker's context window, in percent, asked for
        /// the whole cover (memories, beliefs, goals): a best-effort wish,
        /// not an allocation (`zooid spawn --cover`). On a run and on a
        /// past request. Minted with `trible genid` on 2026-11-20, like every
        /// attribute below.
        "2760EF854F5B4200EE6DD3FB5C025486" as cover_percent: inlineencodings::F64;
        /// The worker model's effective context window in tokens, as the
        /// launch sized the cover against it.
        "A669BF2422A02CD0A0615775AB1D1637" as window: inlineencodings::U256BE;
        /// Exact readable workspace roots, minted 2026-12-23.
        "136611D7CBF2A46881983CDFB4E46EC7" as may_read: inlineencodings::Handle<blobencodings::SimpleArchive>;
        /// Writable workspace roots. A subset of may_read.
        "4D6FA6C22230338EF9E62AB7358D88BB" as may_write: inlineencodings::Handle<blobencodings::SimpleArchive>;
        /// Roots whose rights this run may pass to another declaration.
        "8D29B941FBC1477EB1C954C57622CE6D" as may_delegate: inlineencodings::Handle<blobencodings::SimpleArchive>;
        /// Where [`window`] came from: the `--window` flag, the provider's
        /// own configuration, or a value recorded from an earlier run (with
        /// its date). When no source gave one, why not.
        "A11B538EA9D1D4F2363B1F07379F4775" as window_source: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The characters-per-token estimate the launch converted with. An
        /// estimate, not a count.
        "4E184BB4C14254B12CF22C62944B8937" as chars_per_token: inlineencodings::F64;
        /// How many measured runs [`chars_per_token`] rests on. Absent for a
        /// stated default.
        "7F3CB1F3E6C55E676AF0271AD23BCBC5" as chars_per_token_n: inlineencodings::U256BE;
        /// What [`chars_per_token`] is: which measurement, or that it is a
        /// default for a model with no calibration.
        "04848666DB77C23FB4AA0717267DD642" as chars_per_token_basis: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The whole cover's target in characters: [`cover_percent`] of
        /// [`window`], converted at [`chars_per_token`].
        "19A16D1E322B1438D983CDE566780B80" as cover_target_chars: inlineencodings::U256BE;
        /// The memory characters the cover was rendered with.
        "C0F0039FA7720E7865E87C12E07045A3" as memory_budget: inlineencodings::U256BE;
        /// The characters of the rendered wake: memories, beliefs, goals.
        "00688FBD690AFBD0ADD4CCBF10C56244" as cover_chars: inlineencodings::U256BE;
        /// The characters of the wake rendered with no memory budget: the
        /// beliefs and goals, which always render whole.
        "06802B5A38B326C85E72B7A85E143CCC" as fixed_chars: inlineencodings::U256BE;
        /// The estimated tokens of the whole opening prompt, the provider's
        /// harness overhead included. An estimate.
        "728DC3993E9CF20275552F36637DCA16" as prompt_tokens_estimate: inlineencodings::U256BE;
        /// The fraction of [`window`] the launch left for the work when it
        /// checked the estimate against the window.
        "DDFD4ABA01A3FBD1C19093DC2CFC8D2E" as headroom: inlineencodings::F64;
        /// Why and how the memory part was rendered again with a smaller
        /// budget: the first budget and estimate, the second, and whether
        /// even that is estimated not to fit.
        "32CA9ABDC02633289E1D46F01356C1F2" as cover_reduction: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The cover sizing in words, as the launch printed it.
        "0C2D920B25D94AAC4BF00E9B9C967E8D" as cover_sizing: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The context window the provider itself reported for the run's
        /// model, recorded at settlement (claude's result).
        /// A later launch of the same provider and model may size against it.
        "4C6F000230728ED25E33E3DC15BE3C03" as context_window: inlineencodings::U256BE;
        /// The input tokens of the run's first model call as the provider
        /// reported them, cached and uncached together: harness overhead,
        /// prompt and cover in one total, not a count of the cover.
        /// Recorded at settlement.
        "A77C832D269A2AEEAB5E3A2CF5C2BCC7" as first_call_input_tokens: inlineencodings::U256BE;
        /// Where a declaration places its zooid, when that is not one host
        /// (`PLACE_*`). A place is exactly one of these or one [`host`].
        /// Minted with `trible genid` on 2026-11-24, like every attribute
        /// below.
        "F24D2F33F865F26FBD8675682EB382C0" as place: inlineencodings::GenId;
        /// The model a declaration binds: the immutable entity a native
        /// runtime names its model by in the archive, for these exact
        /// weights, configuration and tokenizer. Opaque here. Absent leaves
        /// the choice to the node.
        "CE06D0F62697451006B4FD7B5CAF6319" as model_spec: inlineencodings::GenId;
        /// A declaration that this one follows; on a brief revision, a
        /// revision of the same zooid that it follows.
        "AFD4D039CB3062423ECF51B0AAFC6B62" as follows: inlineencodings::GenId;
        /// The declaration a run made true. On the run; it says nothing
        /// about the declaration.
        "24F1A90CFCFB27DF1FA78B2FB10B6DB2" as realises: inlineencodings::GenId;
        /// How many bytes of the run's conversation transcript a settlement
        /// archives: everything through its last complete line when the
        /// run's archive step first read it. Recorded once, before the
        /// import, so a replayed settlement imports the same part and never
        /// what a later run appended. For Vibe, the bytes read for its
        /// initial capture, including held-back bytes.
        /// Minted with `trible genid` on 2026-11-26, like every attribute
        /// below unless otherwise marked.
        "992DF5A64837FE283F028149B0CA299F" as archive_end: inlineencodings::U256BE;
        /// The BLAKE3 digest of those [`archive_end`] bytes. For Vibe, a
        /// digest of the named source documents read by the projection.
        "1254841E93B28DF8896F02FEF07B79A9" as archive_digest: inlineencodings::Hash<inlineencodings::Blake3>;
        /// Absolute path of the fresh Vibe home admitted for this run.
        /// Its native journal and headless output are both below it.
        /// Minted with `trible genid` on 2026-11-27.
        "6F5C4180A4B793B75CA88F732D66FCC6" as vibe_home: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Vibe settlement capture receipts: the initial journal prefix and,
        /// if admitted later, the complete export that extends it. Each
        /// receipt binds the record count, prefix digest and source documents.
        /// Minted with `trible genid` on 2026-11-27.
        "EE9F3E3CFC996FEFF21711D79BC9A7FB" as vibe_archive_capture: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Bytes after the transcript's last complete line when the end was
        /// recorded: an unfinished last line (a killed run's), not archived.
        /// Absent when the transcript ended with a complete line.
        "210C5D2D3BC8A6E6DB87CF4AC74D1828" as archive_withheld: inlineencodings::U256BE;
        /// What a settlement's archive step did, in words: archived (with
        /// pieces and bytes), already archived, or why nothing was. One per
        /// attempt that said something new.
        "4D9B338FFF0A45ABA8553BAD17CD85C9" as archive_outcome: inlineencodings::Handle<blobencodings::UTF8String>;
        /// How many bytes the conversation's transcript held when a run that
        /// continues it launched: the earlier contexts' part. The run's own
        /// calls are the ones after it.
        "2524D9660EE6D75B49BC618F98C9FC37" as archive_start: inlineencodings::U256BE;
        /// The bytes of the run's conversation that an import accepted: its
        /// [`archive_end`] once the archive holds them (0 when the
        /// conversation had no complete line, or settlement found
        /// affirmatively that the run left none). For Vibe, the document byte
        /// count of a complete capture. Recorded only on success. The
        /// Claude/Agy resident gate checks this receipt.
        /// Minted with `trible genid` on 2026-11-26.
        "50E91BF01FCEB1DB2D0971938CD23E72" as archive_imported: inlineencodings::U256BE;
        /// The context of the conversation's latest model call, in tokens,
        /// when settlement found it past the context limit: how large the
        /// context was at the end, read from the provider's own transcript,
        /// never a plan. It says nothing of why the run ended (the limit, a
        /// stop, a crash): read it with the run's exit. Absent when the
        /// context was within the limit. Minted with
        /// `trible genid` on 2026-11-26. No longer written since 5 Dec 2026,
        /// when the forecast limit was removed (a context ends at its
        /// compaction, [`TAG_COMPACTED_RUN`], or when full,
        /// [`TAG_CONTEXT_FULL_RUN`]); still read on older runs. Written
        /// again since 10 Dec 2026 by a fed Claude's feeder, when it closes
        /// the agent's input after a turn whose last call was past the
        /// declared share of its window (`spawn::claude_feed`).
        "1574FD9F4C9161477B59D8D0E43DB02B" as life_occupancy: inlineencodings::U256BE;
        /// The context limit that occupancy was past, in tokens: the window
        /// less the largest step and the room kept for the next call's
        /// output (a report reserve before 30 Nov 2026), as settlement
        /// computed it. Minted with `trible genid` on 2026-11-26. No longer
        /// written since 5 Dec 2026, as [`life_occupancy`]; a fed Claude's
        /// feeder writes that share of the window, in tokens.
        "01C54945F4EF9CDC1AAA1173A8D86E9B" as life_limit: inlineencodings::U256BE;
        /// The resident run whose end started this one by itself: it ended
        /// cleanly at its recorded context limit, not at rest, and this run is
        /// its zooid's next context. Absent on a run started by hand, except a
        /// local relaunch of a next context that had archived nothing yet
        /// ([`predecessor_end`]), which starts that next context again. Minted
        /// with `trible genid` on 2026-11-28.
        "46E7D724488062A20D08092899D99D57" as previous_life: inlineencodings::GenId;
        /// Where a local next context's zooid's archived history ended when that
        /// context was started: its predecessor's tail, which the next context
        /// itself never resumes. A relaunch that finds the zooid's history
        /// still ending there finds nothing of this context to continue, and
        /// starts it again as the next context it is. Absent when the
        /// predecessor left no history, or the launch looked for none.
        /// Minted with `trible genid` on 2026-11-29.
        "A7412745127D9D7E57D6F03BB889491A" as predecessor_end: inlineencodings::GenId;
        /// An occurrence's slot: the schedule's own name for one due turn,
        /// e.g. `nightly-care/wiki/2026-12-02` (the purpose and its Berlin
        /// service date). In the occurrence's core. Minted with
        /// `trible genid` on 2026-12-01, like every attribute below.
        "AB8983E78FA510797BC4D31F934ECA45" as slot: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The occurrence a run realised. On the run; a run that has it is
        /// the occurrence started, and its settlement is the occurrence's
        /// end.
        "70EC617BA754A3F21C82695FA35D9425" as occurrence: inlineencodings::GenId;
        /// A portable working directory: a relative path that each host
        /// resolves under its own workdir root, so a declaration made on
        /// one host names a directory on whichever host realises it. On a
        /// declaration, in its core; on an occurrence, an annotation.
        "EECB5BDBE3BA570E2FD584131CD29F18" as relative_workdir: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The declaration an occurrence was submitted under. An annotation:
        /// the occurrence is realised only while that declaration stands.
        "2D38BD68C971E8755D88FF81FF9750C1" as under: inlineencodings::GenId;
    }
}

use std::collections::BTreeSet;
use triblespace::core::collection::CollectionHandle;

/// Exact role destinations requested by a declaration, shared by host and guest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rights {
    pub read: BTreeSet<CollectionHandle>,
    pub write: BTreeSet<CollectionHandle>,
    pub delegate: BTreeSet<CollectionHandle>,
}

impl Rights {
    pub fn read_from(facts: &impl triblespace::core::query::TriblePattern, id: Id) -> Option<Self> {
        use spawn as attrs;
        use triblespace::core::metadata;
        let rights = Rights {
            read: find!(root: CollectionHandle, pattern!(facts,[{id @ attrs::may_read: ?root}]))
                .collect(),
            write: find!(root: CollectionHandle, pattern!(facts,[{id @ attrs::may_write: ?root}]))
                .collect(),
            delegate:
                find!(root: CollectionHandle, pattern!(facts,[{id @ attrs::may_delegate: ?root}]))
                    .collect(),
        };
        let scoped = exists!(pattern!(facts,[{id @ metadata::tag: TAG_SCOPED}]));
        (scoped || rights != Rights::default()).then_some(rights)
    }
}
