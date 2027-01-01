//! Canonical Voice records and narrow, query-driven projections.
//!
//! Live semantics begin only at records carrying [`KIND_LIVE_RECORD`]. The
//! native writer emits that marker; marker-free historical evidence may
//! coexist in the collection but is semantically inert. Ordinary reads query
//! the maintained fact archive at the point of use. They never materialize a
//! second catalog, validate intrinsic ids, or impose a closed-world shape on
//! the collection.

pub mod device;
pub mod mcp;
mod operations;
pub mod options;
pub mod routing;
pub mod stream;
pub mod synthesis;
#[cfg(feature = "voice")]
pub mod worker;
#[cfg(feature = "discord-hearing")]
pub use mary::models::voxtral::voiceprint::{VoiceprintCalibration, DEFAULT_CALIB_POS_QUANTILE};
#[cfg(feature = "discord-hearing")]
pub use operations::{
    decode_wav_16k_mono, fit_and_calibrate_voiceprint_from_clips,
    fit_and_calibrate_voiceprint_with_ears, fit_voiceprint_from_clips,
    CalibratedVoiceprintEnrollment, LoadedCampPlusBank, LoadedSpeakerBank,
    VoiceprintEnrollmentSummary, VoiceprintFitStats, VOICEPRINT_ACTIVE_RMS_THRESHOLD,
    VOICEPRINT_DEFAULT_CG_ITERS, VOICEPRINT_DEFAULT_SHRINK_FRAC, VOICEPRINT_SAMPLES_PER_FRAME,
    VOICEPRINT_SAMPLE_RATE,
};
pub use operations::{
    Channel, EnrolledVoiceprint, RoutePolicy, RouteReceipt, Voice, VOICEPRINT_FORMAT_CP01,
};

use anyhow::{anyhow, bail, ensure, Context, Result};
use std::collections::{BTreeSet, HashSet};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::*;

use crate::schemas::voice::{
    route, utterance, voiceprint, CHANNEL_SAY, CHANNEL_SHOUT, KIND_LIVE_RECORD, KIND_ROUTE,
    KIND_UTTERANCE, KIND_VOICEPRINT, KIND_VOICEPRINT_RETIRE,
};

pub type IntervalValue = Inline<inlineencodings::NsTAIInterval>;
pub type PriorityValue = Inline<inlineencodings::U256BE>;
pub type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;
pub type AudioHandle = Inline<inlineencodings::Handle<blobencodings::RawBytes>>;
pub type VoiceprintHandle = Inline<inlineencodings::Handle<blobencodings::RawBytes>>;

pub const AUDIO_WAV_MIME: &str = "audio/wav";
pub const VOICEPRINT_FORMAT_VP03: &str = "VP03-voxtral-l16";
const VP03_MAGIC: &[u8; 4] = b"VP03";

// TODO: Shadowmodel
/// One decodable route row selected by a point-of-use query.
///
/// Several rows may describe the same entity in an open-world collection.
/// Callers choose the generation and ordering relevant to their operation;
/// this projection deliberately does not impose hidden cardinality rules.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteRow {
    pub id: Id,
    pub channel: String,
    /// The handle of the device pattern's text.
    pub device: TextHandle,
    pub priority: u64,
    pub updated_at: (i128, i128),
}

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

/// The content handle of `value` as text.
pub fn text_handle(value: &str) -> TextHandle {
    value.to_owned().to_blob().get_handle()
}

/// Construct one live route preference.
pub fn route_record(
    channel: &str,
    device: &str,
    priority: PriorityValue,
    updated_at: IntervalValue,
) -> Fragment {
    entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_ROUTE,
        metadata::updated_at: updated_at,
        route::channel: channel,
        route::device: device,
        route::priority: priority,
    }
}

/// Construct one live utterance around already-stored payloads.
pub fn utterance_record(
    channel: &str,
    text: TextHandle,
    audio: Option<AudioHandle>,
    mime: Option<&str>,
    created_at: IntervalValue,
) -> Fragment {
    entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_UTTERANCE,
        metadata::created_at: created_at,
        utterance::channel: channel,
        utterance::text: text,
        utterance::audio?: audio.as_ref(),
        utterance::mime?: mime,
    }
}

/// Build one complete live utterance and carry its text/audio payloads.
pub fn utterance_fragment(
    channel: &str,
    text: &str,
    audio: Option<Vec<u8>>,
    created_at: IntervalValue,
) -> Result<Fragment> {
    if !matches!(channel, CHANNEL_SAY | CHANNEL_SHOUT) {
        bail!("new Voice utterance has invalid channel {channel:?}; expected say or shout");
    }
    let (lower, upper): (i128, i128) = created_at
        .try_from_inline()
        .map_err(|error| anyhow!("decode new Voice utterance timestamp: {error:?}"))?;
    if lower != upper {
        bail!("new Voice utterance timestamp must be a point interval");
    }
    let mut fragment = Fragment::empty();
    let text = fragment.put::<blobencodings::UTF8String, _>(text.to_owned());
    let audio = audio.map(|bytes| fragment.put::<blobencodings::RawBytes, _>(bytes));
    fragment += utterance_record(
        channel,
        text,
        audio,
        audio.map(|_| AUDIO_WAV_MIME),
        created_at,
    );
    Ok(fragment)
}

/// Query the complete, decodable live route rows for one channel.
///
/// Typed query conversion is the compatibility boundary: evidence written by
/// a different schema generation is skipped rather than turning one unknown
/// row into a failure for the whole collection. Unknown additional facts and
/// non-canonical entity ids have no effect on this projection.
pub fn route_rows<P>(facts: &P, channel: &str) -> Vec<RouteRow>
where
    P: TriblePattern,
{
    find!(
        (
            id: Id,
            device: TextHandle,
            priority: u64,
            updated_at: (i128, i128)
        ),
        pattern!(facts, [{
            ?id @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_ROUTE,
                route::channel: channel.to_owned(),
                route::device: ?device,
                route::priority: ?priority,
                metadata::updated_at: ?updated_at,
        }])
    )
    .filter_map(|(id, device, priority, updated_at)| {
        (updated_at.0 == updated_at.1).then(|| RouteRow {
            id,
            channel: channel.to_owned(),
            device,
            priority,
            updated_at,
        })
    })
    .collect()
}

/// Validate a `VP03` binary voiceprint payload without requiring `mary`:
/// `VP03` magic + `dim: u32` (`> 0`) + `4 * dim` finite little-endian `f32` values.
pub fn validate_vp03_bytes(bytes: &[u8]) -> Result<usize> {
    ensure!(
        bytes.len() >= 8,
        "VP03 voiceprint truncated: {} bytes (need at least 8)",
        bytes.len()
    );
    ensure!(
        &bytes[0..4] == VP03_MAGIC,
        "voiceprint payload does not start with VP03 magic"
    );
    let dim = u32::from_le_bytes(bytes[4..8].try_into().expect("4-byte dim")) as usize;
    ensure!(dim > 0, "VP03 voiceprint dim must be positive");
    let expected = 8usize
        .checked_add(
            dim.checked_mul(16)
                .context("VP03 voiceprint dim overflow")?,
        )
        .context("VP03 voiceprint byte length overflow")?;
    ensure!(
        bytes.len() == expected,
        "VP03 voiceprint byte length {} does not match dim {dim} (expected {expected})",
        bytes.len()
    );
    for (idx, chunk) in bytes[8..].chunks_exact(4).enumerate() {
        let value = f32::from_le_bytes(chunk.try_into().expect("4-byte f32"));
        ensure!(
            value.is_finite(),
            "VP03 voiceprint float at index {idx} is non-finite"
        );
    }
    Ok(dim)
}

#[derive(Clone, Debug, PartialEq)]
pub struct VoiceprintRow {
    pub id: Id,
    pub person: Id,
    pub data: VoiceprintHandle,
    pub min_score: f64,
    pub format: TextHandle,
    pub created_at: (i128, i128),
}

/// Build one live speaker voiceprint snapshot linked to a Relations `person`.
pub fn voiceprint_fragment(
    person: Id,
    data: Vec<u8>,
    min_score: f64,
    format: &str,
    supersedes: &[Id],
    created_at: IntervalValue,
) -> Result<Fragment> {
    ensure!(min_score.is_finite(), "voiceprint min_score must be finite");
    ensure!(
        !format.trim().is_empty(),
        "voiceprint format must not be empty"
    );
    if format == VOICEPRINT_FORMAT_VP03 {
        validate_vp03_bytes(&data)?;
    } else if format == VOICEPRINT_FORMAT_CP01 {
        operations::cp01_values(&data, min_score)?;
    }
    let (lower, upper): (i128, i128) = created_at
        .try_from_inline()
        .map_err(|error| anyhow!("decode new Voice voiceprint timestamp: {error:?}"))?;
    ensure!(
        lower == upper,
        "new Voice voiceprint timestamp must be a point interval"
    );
    let mut fragment = Fragment::empty();
    let data = fragment.put::<blobencodings::RawBytes, _>(data);
    let format = fragment.put::<blobencodings::UTF8String, _>(format.to_owned());
    let supersedes: BTreeSet<Id> = supersedes.iter().copied().collect();
    fragment += entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_VOICEPRINT,
        voiceprint::person: &person,
        voiceprint::data: data,
        voiceprint::min_score: min_score,
        voiceprint::format: format,
        metadata::supersedes*: supersedes,
        metadata::created_at: created_at,
    };
    Ok(fragment)
}

/// Build one live retirement record superseding a Relations `person`'s active voiceprint heads.
pub fn voiceprint_retire_fragment(
    person: Id,
    supersedes: &[Id],
    created_at: IntervalValue,
) -> Result<Fragment> {
    let (lower, upper): (i128, i128) = created_at
        .try_from_inline()
        .map_err(|error| anyhow!("decode Voice voiceprint retire timestamp: {error:?}"))?;
    ensure!(
        lower == upper,
        "Voice voiceprint retire timestamp must be a point interval"
    );
    let supersedes: BTreeSet<Id> = supersedes.iter().copied().collect();
    Ok(entity! {
        metadata::tag: &KIND_LIVE_RECORD,
        metadata::tag: &KIND_VOICEPRINT_RETIRE,
        voiceprint::person: &person,
        metadata::supersedes*: supersedes,
        metadata::created_at: created_at,
    })
}

/// Return all causally maximal `KIND_VOICEPRINT` and `KIND_VOICEPRINT_RETIRE` head IDs for `person`.
pub fn voiceprint_head_ids<P>(facts: &P, person: Id) -> Vec<Id>
where
    P: TriblePattern,
{
    let nodes: HashSet<Id> = find!(
        id: Id,
        or!(
            pattern!(facts, [{
                ?id @
                    metadata::tag: KIND_LIVE_RECORD,
                    metadata::tag: KIND_VOICEPRINT,
                    voiceprint::person: person,
            }]),
            pattern!(facts, [{
                ?id @
                    metadata::tag: KIND_LIVE_RECORD,
                    metadata::tag: KIND_VOICEPRINT_RETIRE,
                    voiceprint::person: person,
            }]),
        )
    )
    .collect();
    let superseded: HashSet<Id> = find!(
        (child: Id, parent: Id),
        pattern!(facts, [{ ?child @ metadata::supersedes: ?parent }])
    )
    .filter(|(child, parent)| nodes.contains(child) && nodes.contains(parent))
    .map(|(_, parent)| parent)
    .collect();
    let mut heads: Vec<Id> = nodes.difference(&superseded).copied().collect();
    heads.sort();
    heads
}

/// Query all causally maximal active (unretired) live voiceprint rows.
pub fn active_voiceprint_rows<P>(facts: &P) -> Vec<VoiceprintRow>
where
    P: TriblePattern,
{
    let all_nodes: HashSet<(Id, Id)> = find!(
        (id: Id, person: Id),
        or!(
            pattern!(facts, [{
                ?id @
                    metadata::tag: KIND_LIVE_RECORD,
                    metadata::tag: KIND_VOICEPRINT,
                    voiceprint::person: ?person,
            }]),
            pattern!(facts, [{
                ?id @
                    metadata::tag: KIND_LIVE_RECORD,
                    metadata::tag: KIND_VOICEPRINT_RETIRE,
                    voiceprint::person: ?person,
            }]),
        )
    )
    .collect();
    let node_ids: HashSet<Id> = all_nodes.iter().map(|(id, _)| *id).collect();
    let superseded: HashSet<Id> = find!(
        (child: Id, parent: Id),
        pattern!(facts, [{ ?child @ metadata::supersedes: ?parent }])
    )
    .filter(|(child, parent)| node_ids.contains(child) && node_ids.contains(parent))
    .map(|(_, parent)| parent)
    .collect();

    let mut rows: Vec<VoiceprintRow> = find!(
        (
            id: Id,
            person: Id,
            data: VoiceprintHandle,
            min_score: f64,
            format: TextHandle,
            created_at: (i128, i128)
        ),
        pattern!(facts, [{
            ?id @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_VOICEPRINT,
                voiceprint::person: ?person,
                voiceprint::data: ?data,
                voiceprint::min_score: ?min_score,
                voiceprint::format: ?format,
                metadata::created_at: ?created_at,
        }])
    )
    .filter_map(|(id, person, data, min_score, format, created_at)| {
        (!superseded.contains(&id) && created_at.0 == created_at.1 && min_score.is_finite()).then(
            || VoiceprintRow {
                id,
                person,
                data,
                min_score,
                format,
                created_at,
            },
        )
    })
    .collect();
    rows.sort_by(|a, b| a.person.cmp(&b.person).then_with(|| a.id.cmp(&b.id)));
    rows
}

/// Validate only payloads carried by one staged Voice fragment.
///
/// This is a publication-boundary check over the fragment's own attachment
/// store, not a rescan of ambient Voice history. Record constructors already
/// establish their modeled shape. The query merely finds every staged live
/// utterance payload and proves that the fragment itself carries decodable
/// bytes for it before publication.
pub fn validate_staged_payloads(fragment: &mut Fragment) -> Result<()> {
    let attachments = fragment
        .blobs_mut()
        .snapshot()
        .context("freeze staged Voice attachments")?;

    for (id, text) in find!(
        (id: Id, text: TextHandle),
        pattern!(fragment.facts(), [{
            ?id @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_UTTERANCE,
                utterance::text: ?text,
        }])
    ) {
        let _: anybytes::View<str> = attachments
            .get(text)
            .with_context(|| format!("read staged Voice utterance {} text", fmt_id(id)))?;
    }

    for (id, audio) in find!(
        (id: Id, audio: AudioHandle),
        pattern!(fragment.facts(), [{
            ?id @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_UTTERANCE,
                utterance::audio: ?audio,
        }])
    ) {
        let _: anybytes::Bytes = attachments
            .get(audio)
            .with_context(|| format!("read staged Voice utterance {} audio", fmt_id(id)))?;
    }

    for (id, data, format) in find!(
        (id: Id, data: VoiceprintHandle, format: TextHandle),
        pattern!(fragment.facts(), [{
            ?id @
                metadata::tag: KIND_LIVE_RECORD,
                metadata::tag: KIND_VOICEPRINT,
                voiceprint::data: ?data,
                voiceprint::format: ?format,
        }])
    ) {
        let format_str: anybytes::View<str> = attachments
            .get(format)
            .with_context(|| format!("read staged Voice voiceprint {} format", fmt_id(id)))?;
        let payload: anybytes::Bytes = attachments
            .get(data)
            .with_context(|| format!("read staged Voice voiceprint {} data", fmt_id(id)))?;
        if format_str.as_ref() == VOICEPRINT_FORMAT_VP03 {
            validate_vp03_bytes(payload.as_ref())
                .with_context(|| format!("validate staged Voice voiceprint {}", fmt_id(id)))?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use hifitime::Epoch;
    use triblespace::core::id::ExclusiveId;

    use super::*;

    fn point(seconds: f64) -> IntervalValue {
        let epoch = Epoch::from_tai_seconds(seconds);
        (epoch, epoch).try_to_inline().unwrap()
    }

    #[test]
    fn marker_free_history_is_semantically_inert() {
        let legacy = entity! {
            metadata::tag: &KIND_ROUTE,
            metadata::updated_at: point(1.0),
            route::channel: CHANNEL_SAY,
            route::device: "Legacy speaker",
            route::priority: 0_u64.to_inline(),
        };
        assert!(!legacy.facts().is_empty());
        assert!(route_rows(legacy.facts(), CHANNEL_SAY).is_empty());
    }

    #[test]
    fn live_projection_is_open_world_and_treats_ids_as_opaque() {
        let route = route_record(CHANNEL_SAY, "AirPods", 0_u64.to_inline(), point(2.0));
        assert_eq!(route_rows(route.facts(), CHANNEL_SAY).len(), 1);

        let id = route.root().unwrap();
        let mut extended = route.into_facts();
        extended += entity! { ExclusiveId::force_ref(&id) @
            metadata::created_at: point(3.0)
        }
        .into_facts();
        let rows = route_rows(&extended, CHANNEL_SAY);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
    }

    #[test]
    fn route_query_projects_a_complete_generation() {
        let at = point(4.0);
        let generation = route_record(CHANNEL_SHOUT, "Reachy", 0_u64.to_inline(), at)
            + route_record(CHANNEL_SHOUT, "MacBook", 1_u64.to_inline(), at);
        let mut rows = route_rows(generation.facts(), CHANNEL_SHOUT);
        rows.sort_by_key(|row| row.priority);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].device, text_handle("Reachy"));
        assert_eq!(rows[1].device, text_handle("MacBook"));

        let non_point = (Epoch::from_tai_seconds(4.0), Epoch::from_tai_seconds(5.0))
            .try_to_inline()
            .unwrap();
        let invalid = route_record(CHANNEL_SHOUT, "Time warp", 0_u64.to_inline(), non_point);
        assert!(route_rows(invalid.facts(), CHANNEL_SHOUT).is_empty());
    }

    #[test]
    fn staged_payload_validation_never_falls_back_to_ambient_storage() {
        let mut missing =
            utterance_record(CHANNEL_SAY, Inline::new([0x71; 32]), None, None, point(5.0));
        let error = validate_staged_payloads(&mut missing).unwrap_err();
        assert!(format!("{error:#}").contains("text"));

        let mut complete = utterance_fragment(
            CHANNEL_SAY,
            "carried locally",
            Some(vec![1, 2, 3]),
            point(6.0),
        )
        .unwrap();
        validate_staged_payloads(&mut complete).unwrap();
    }
}
