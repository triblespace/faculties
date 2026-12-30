//! Rules schema: the colony's reactive rule environment ("the nervous system").
//!
//! One root collection holds four kinds of facts, as the reactive collection
//! environment requires: rule revisions (authored as text, see
//! `src/rules/*.rules`), one execution reading that selects them, sensor
//! observations, and the driver's concluded requests.
//!
//! A sensor tick is one intrinsically identified entity: its kind, its
//! observation time, and every positive observation made at that moment. The
//! rule language is positive only, so absence is a sensor not publishing, and a
//! rule joins its premises within one tick. An old `quota_ok` can therefore
//! never pair with a newly eligible goal. Conclusions carry no tick in their
//! core, so evaluating the same facts again names the same request.
//!
//! A concluded request is a request, never permission. The ignite effector
//! that once acted on these recorded each decision as an effect entity beside
//! the request: launched, with the spawn request it wrote, or skipped, with
//! the reason. It was removed on 2026-11-24; the effect vocabulary stays so
//! its facts keep their meaning, and nothing writes it any more.
//!
//! Every id below was minted with `trible genid` on 2026-11-17. Attributes use
//! the explicit-anchor form, so each value encoding participates in identity;
//! rule text therefore binds attributes through `attribute.id()`, never through
//! these anchor literals.

use triblespace::macros::id_hex;
use triblespace::prelude::*;

/// Stable extrinsic scope for the Rules collection, named `rules`.
///
/// Minted with `trible genid` on 2026-11-17:
/// `61B6EB33E59ED41B719F6FFB925769C1`.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("61B6EB33E59ED41B719F6FFB925769C1");

/// Kind marker of one sensor tick.
///
/// Minted with `trible genid` on 2026-11-17:
/// `0E6BBFAE1DCBA232411D0B5069BA10A9`.
pub const KIND_TICK: Id = id_hex!("0E6BBFAE1DCBA232411D0B5069BA10A9");

/// The environment whose execution reading selects the colony's rules
/// (`reactive::collection::schema::reading_of`).
///
/// Minted with `trible genid` on 2026-11-17:
/// `934A35DA7C68AC968075FF13726ED440`.
pub const ENVIRONMENT_ANCHOR: Id = id_hex!("934A35DA7C68AC968075FF13726ED440");

/// The ignite rule's revision, as written in `src/rules/ignite.rules`.
pub const IGNITE_REVISION: Id = id_hex!("CD7AE21BC2F0E6D765466116C73DF819");

/// Stored idle-doing program. This revision and the idle vocabulary were
/// minted with `trible genid` on 2026-12-17.
pub const IDLE_REVISION: Id = id_hex!("5852B2A1228C7A8A457E4CF120383E7C");
/// Previous idle rule selected a sensor which already decided the deadline.
pub const SENSOR_IDLE_REVISION: Id = id_hex!("23E41A56FD1E22727CFE140B7DB83962");

/// Stored peer-silence program (`src/rules/peer_silence.rules`). This revision
/// and the peer-silence vocabulary below were minted with `trible genid` on
/// 2026-12-17 (goal `1d03b3a7`).
pub const PEER_SILENCE_REVISION: Id = id_hex!("CFAA890D1015F5D429E8A27716626969");

/// The same clock rule for a peer reporting a typed signing-key handle.
pub const KEYED_PEER_SILENCE_REVISION: Id = id_hex!("27C83400FE39CAFD08E588EAFBD76849");

/// Kind marker of one host's peer-silence watch configuration register entry.
/// Minted with `trible genid` on 2026-12-17.
pub const KIND_PEER_SILENCE_WATCH: Id = id_hex!("3E3102A377C2FED96488EB084B6CC5AF");

/// Kind marker used to derive a host's deterministic peer-silence warning
/// `demand_event` ID (`(KIND_PEER_SILENCE_WARNING, host, alert)`).
/// Minted with `trible genid` on 2026-12-17.
pub const KIND_PEER_SILENCE_WARNING: Id = id_hex!("E5489229BD7E6FE6380456797311965F");

/// Kind marker used to derive a host's deterministic peer-silence recovery
/// `demand_event` ID (`(KIND_PEER_SILENCE_RECOVERY, host, alert)`).
/// Minted with `trible genid` on 2026-12-17.
pub const KIND_PEER_SILENCE_RECOVERY: Id = id_hex!("B535F23A22E2B14A0546DC758EC47058");

/// Stored scheduled-occurrence program (`src/rules/schedule.rules`). This
/// revision and the schedule vocabulary below were minted with `trible genid`
/// on 2026-12-18 (goal `ae9b7d50`).
pub const SCHEDULE_REVISION: Id = id_hex!("A7DB3AD21DA2D5C078656BBABC7FEB88");

/// Kind marker used to derive the stable per-`(host, key)` anchor ID for a
/// schedule register. Minted with `trible genid` on 2026-12-18.
pub const KIND_SCHEDULE_ANCHOR: Id = id_hex!("00E6DC3CAFD1217D468A1C3148FF3130");

/// Kind marker of one schedule configuration register entry.
/// Minted with `trible genid` on 2026-12-18.
pub const KIND_SCHEDULE: Id = id_hex!("6CE285C6B5F620E1050567DC3FE16187");

/// Tag marker of a disabled/disarmed schedule register entry.
/// Minted with `trible genid` on 2026-12-18.
pub const TAG_SCHEDULE_DISABLED: Id = id_hex!("D6DA5B8C595B608D9370C017F9251CB9");

/// Historical ask-jp revision, retained for interpreting stored readings.
pub const ASK_JP_REVISION: Id = id_hex!("CDE937E729EEDD5B56BA737AECCC1039");

/// Kind marker of one effector decision about one concluded request. Past
/// vocabulary: nothing writes it any more.
///
/// Minted with `trible genid` on 2026-11-20:
/// `BB26DE3AF498FE2A477689A58C27C90C`.
pub const KIND_EFFECT: Id = id_hex!("BB26DE3AF498FE2A477689A58C27C90C");

pub mod rules {
    use super::*;
    attributes! {
        /// Minimum silence in seconds for this execution reading.
        "0ABBDDCACF13EC3328C1F92A14B3A431" as idle_seconds: inlineencodings::U256BE;
        /// Reading under which this sensor observed the subtree.
        "4FD6E8DDBD7AA8CCB4819224133B06DA" as observed_under: inlineencodings::GenId;
        /// Goal in the committed lane (or recorded as `doing`) with no
        /// standing blocker at this observation. The name predates the lanes.
        "E3A6EA1190D1100580EBC463E7A88C1C" as doing: inlineencodings::GenId;
        /// Latest observed subtree activity, before or after its deadline.
        "087D4F14607496A11ED4676417F0C9B3" as activity_event: inlineencodings::GenId;
        /// Time at which this observed activity would be old enough.
        "C227F4A7176DC7B90755DEFD8A6D6DFB" as idle_deadline: inlineencodings::NsTAIInterval;
        /// Historical sensor: most recent event in the subtree whose quiet interval elapsed.
        "74864A531532DE7D3B6FC19C2A88A23A" as quiet_after: inlineencodings::GenId;
        /// Request core, together with idle_after.
        "D68F56C82034E15C78C31494D392C9EF" as idle_for: inlineencodings::GenId;
        "502C668EFB523F4B3DE9993C2D132D68" as idle_after: inlineencodings::GenId;
        /// Minimum peer health silence in seconds for a host's watch config.
        "FC6C946B8D63157194072CA3F962676D" as peer_silence_seconds: inlineencodings::U256BE;
        /// Peer endpoint watched by a host's peer-silence watch config (repeated).
        "C6B18C11A25DF05539BF0965AB3CD5A5" as watched_peer: inlineencodings::ED25519PublicKey;
        /// Typed signing-key counterpart of `watched_peer`.
        "3F29619008796530FAB1D1814B0D494B" as watched_peer_key: inlineencodings::Handle<triblespace::core::signing::SigningPublicKey>;
        /// Peer endpoint observed in `swarm_health` by the peer-silence sensor.
        "8C43612F25A6125D7AE1F1FF40DD7AF2" as observed_peer: inlineencodings::ED25519PublicKey;
        /// Typed signing-key counterpart of `observed_peer`.
        "2E693350DCB7D898B23A4D176E4290DB" as observed_peer_key: inlineencodings::Handle<triblespace::core::signing::SigningPublicKey>;
        /// Latest `swarm_health` report entity seen for `observed_peer`.
        "5CF4674BF23233D7E8F100966746163F" as latest_report: inlineencodings::GenId;
        /// Time at which `latest_report` would be old enough to conclude peer silence.
        "7AB06D2B0064B4683F039DD41DBC2BEC" as silence_deadline: inlineencodings::NsTAIInterval;
        /// Peer-silence conclusion core, together with `silent_after`.
        "7D11420BBC752A496BA1F848F85DA0FF" as silent_peer: inlineencodings::ED25519PublicKey;
        /// Typed signing-key counterpart of `silent_peer`.
        "C738459440195ADB74379805E245A527" as silent_peer_key: inlineencodings::Handle<triblespace::core::signing::SigningPublicKey>;
        /// Latest report entity after which `silent_peer` went silent.
        "DA0F03F6624173811B50D84F4ABE3FCF" as silent_after: inlineencodings::GenId;
        /// Peer-silence conclusion annotation: observation that triggered the alert.
        "392EA5F9E70A30C6CCAA80700F42236D" as alerted_in: inlineencodings::GenId;
        /// Core link to the concluded peer-silence alert entity inside derived
        /// warning and recovery demand-event IDs.
        "5A646EEE09CE0FC5EA76C4E6E8AD28FD" as raised_alert: inlineencodings::GenId;
        /// Stable per-`(host, key)` anchor that links revisions of a schedule register.
        "1D8C50613E3C2988C328BA17952E9D76" as schedule_anchor: inlineencodings::GenId;
        /// Canonical cadence string on a schedule register entry (e.g. `daily 07:30 Europe/Berlin` or `every 3600s`).
        "1C0F3333D49FD61366F9624C40BEA4CD" as schedule_cadence: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Sensor observation: schedule anchor awaiting its due time.
        "E35E72E610F987F3A0AF10EB56296DF8" as scheduled_anchor: inlineencodings::GenId;
        /// Sensor observation: slot name for this scheduled occurrence.
        "2177138B8C313DE6DA9BF5203876B2D6" as scheduled_slot: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Sensor observation: exact TAI instant when `scheduled_slot` comes due.
        "294956165398107B903B61340A96E4FB" as schedule_due_at: inlineencodings::NsTAIInterval;
        /// Schedule conclusion core, together with `due_slot`.
        "E793B75ED31C3900BF07F2019A3C9CD0" as due_schedule: inlineencodings::GenId;
        /// Schedule conclusion core: slot name that came due.
        "B6B6F5F0AEF90CBF7D70CED013646636" as due_slot: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Schedule conclusion support annotation: sensor observation that became due.
        "000D5BE71434E7D7F9757F6A203DCCE6" as due_in: inlineencodings::GenId;
        /// Sensor: at this tick the goal was eligible for ignition.
        "D2FB20C0266A3F4189A99A5E9BE1484D" as eligible: inlineencodings::GenId;
        /// Sensor: at this tick the weekly Claude quota was under or on pace,
        /// read from this fresh quota observation.
        "A1AD2E962FB16C5ADFB728E7ED962A0E" as quota_ok: inlineencodings::GenId;
        /// Sensor: at this tick this goal was an open `#ask-jp` question.
        "AACF28A0A4A935CF23F0D52DB8E64112" as ask_open: inlineencodings::GenId;
        /// Sensor: at this tick JP had not been asked in the last 24 h; the
        /// value is the last asking (the Unix epoch when never asked).
        "88FB66645F911BB4E88524A86DBEC137" as ask_quiet_since: inlineencodings::NsTAIInterval;
        /// Conclusion core: a request to run a zooid on this goal.
        "9B272F23F6269B7D7429FD0E17DACFCE" as run_for: inlineencodings::GenId;
        /// Conclusion annotation: a tick whose observations supported the request.
        "47576FB2796DFD5220AEE9E8B581D1B5" as requested_in: inlineencodings::GenId;
        /// Conclusion core: a request to nudge JP about the open questions, once
        /// per quiet period since this last asking.
        "47770310366735B6C130B69DCB76C04F" as nudge_after: inlineencodings::NsTAIInterval;
        /// Conclusion annotation: an open question the nudge carries.
        "8A5FAA5D6139AA07FF6274C8AD2D0AA7" as nudge_about: inlineencodings::GenId;
        /// Conclusion annotation: a tick whose observations supported the nudge.
        "4923B4217188AF87C62297E3EEC92EA1" as nudge_in: inlineencodings::GenId;
        /// Effect core: the concluded request this decision is about (minted
        /// 2026-11-20). Past vocabulary, like the two below it: nothing
        /// writes them any more.
        "CBCB8BC516EA38AB31FAA7A947451535" as effect_on: inlineencodings::GenId;
        /// Effect annotation: what the effector did, or why it did nothing.
        "BB912A75C195BC84EC5B80A55369C2AA" as effect_reason: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Effect annotation: the spawn request the effector wrote and kept.
        "236E59B982AE1A38FC157AE60DB2073F" as effect_spawn_request: inlineencodings::GenId;
    }
}

/// Malleable Avalanche view and ephemeral demand vocabulary (minted with
/// `trible genid` on 2026-12-12, goal `ea6605e9`).
pub mod view {
    use super::*;

    /// Kind marker for a stored malleable view revision.
    pub const KIND_VIEW_REVISION: Id = id_hex!("0CBAEAC91B819ED28CFC593E58B5E2C7");
    /// Derived pace state: usage at or under elapsed window share.
    pub const PACE_UNDER: Id = id_hex!("52B8F5D10679CAE4B74E022D9EB6B91B");
    /// Derived pace state: usage strictly above elapsed window share.
    pub const PACE_OVER: Id = id_hex!("15B69605B56E644B749211C20B154B5A");
    /// Derived habit due state: cooldown elapsed (`elapsed >= cooldown`).
    pub const DUE_NOW: Id = id_hex!("8B38C494FF13F421DB9682C07576344B");
    /// Derived habit due state: still inside cooldown (`elapsed < cooldown`).
    pub const DUE_COOLING: Id = id_hex!("54A4F612EBF483AA7AC1C7595909F552");

    attributes! {
        /// Links a view revision entity to each Avalanche rule revision it runs.
        "A06109789563040C7D62132B80F746F9" as view_rule: inlineencodings::GenId;
        /// Ephemeral demand: target entity in the frozen reading snapshot.
        "4361D2F7FFE63B6F16115BD3D2B67029" as demand_target: inlineencodings::GenId;
        /// Ephemeral demand: explicit as-of evaluation time (never wall clock).
        "59105BB21CD4905ABD55AC367B202219" as demand_as_of: inlineencodings::NsTAIInterval;
        /// Answer entity's explicit link back to the ephemeral demand entity.
        "7937BDB2B11F905D7104858B3E25D1FF" as answers: inlineencodings::GenId;
        /// Derived elapsed share of a rate-limit window, in percent.
        "CE105901D44FAB687D5966DB166D02F3" as elapsed_percent: inlineencodings::F64;
        /// Derived pace delta: `used_percent - elapsed_percent`.
        "64639BD3FC6BA3ABAE747B6885CE6171" as pace_delta: inlineencodings::F64;
        /// Derived pace classification (`PACE_UNDER` or `PACE_OVER`).
        "8672374EB8076CFDC0D4E69EC97531E9" as pace_state: inlineencodings::GenId;
        /// Snapshot-boundary projection: latest completion time of a habit (or Unix epoch 0).
        "580882B80B88489D50C22F047546A6BE" as snapshot_last_done: inlineencodings::NsTAIInterval;
        /// Snapshot-boundary projection: parsed cooldown duration of a habit.
        "1876A67F67107D56D581736405CFB01C" as snapshot_cooldown: inlineencodings::NsDuration;
        /// Derived elapsed duration (e.g. `as_of - snapshot_last_done`).
        "1A2375066103B957A351D959D174BB4F" as elapsed_duration: inlineencodings::NsDuration;
        /// Derived habit due classification (`DUE_NOW` or `DUE_COOLING`).
        "4F2A16FF7E958D4B91350B3360F055E3" as due_state: inlineencodings::GenId;
    }
}
