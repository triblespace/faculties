//! Typed Voice persistence; routing reads close before any device or model work.

use crate::clock;
#[cfg(test)]
use crate::collection_names::open_configured;
use crate::schemas::voice::{CHANNEL_SAY, CHANNEL_SHOUT, COLLECTION_SCOPE_ID};
#[cfg(test)]
use crate::storage::open_pile_strict_as;
use crate::storage::FacultySnapshot;
use crate::storage::{AcquiringReader, Authored, Commit, FactArchive, Noted};
use crate::voice as voice_model;
use anyhow::{bail, ensure, Context, Result};
#[cfg(feature = "discord-hearing")]
use std::collections::HashMap;
use std::path::PathBuf;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
#[cfg(test)]
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
use triblespace::core::collection::Collection;
#[cfg(test)]
use triblespace::core::collection::CollectionStoreExt;
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::*;

use super::routing::{classify, DeviceClass};

#[cfg(test)]
use crate::schemas::voice::KIND_LIVE_RECORD;

type U256 = Inline<inlineencodings::U256BE>;

// Default routing policy, used when the pile holds no `route set` for a channel.
// `say` lists ONLY private devices (the classifier rejects anything else anyway);
// `shout` is the public broadcast ladder.
const DEFAULT_SAY_DEVICES: &[&str] = &["AirPods Max", "AirPods Pro", "AirPods", "Headphones"];
const DEFAULT_SHOUT_DEVICES: &[&str] = &[
    "Reachy Mini Audio",
    "Studio Display Speakers",
    "MacBook Pro Speakers",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Say,
    Shout,
}
impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Say => CHANNEL_SAY,
            Self::Shout => CHANNEL_SHOUT,
        }
    }
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.to_ascii_lowercase().as_str() {
            CHANNEL_SAY => Ok(Self::Say),
            CHANNEL_SHOUT => Ok(Self::Shout),
            _ => bail!("unknown channel {raw:?}; use say or shout"),
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoutePolicy {
    pub channel: Channel,
    pub devices: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct RouteReceipt {
    pub policy: RoutePolicy,
    pub ignored_private_patterns: Vec<String>,
}

/// CP01 is a headerless unit vector of 192 little-endian f32 values.
pub const VOICEPRINT_FORMAT_CP01: &str = "cp01";

pub(super) fn cp01_values(data: &[u8], min_score: f64) -> Result<[f32; 192]> {
    ensure!(
        (-1.0..=1.0).contains(&min_score),
        "invalid CP01 cosine cutoff"
    );
    ensure!(data.len() == 768, "expected 768 CP01 bytes");
    let values =
        std::array::from_fn(|i| f32::from_le_bytes(data[i * 4..][..4].try_into().unwrap()));
    let squared_norm = values.iter().map(|x| x * x).sum::<f32>();
    ensure!(
        (squared_norm - 1.0).abs() <= 1e-5,
        "expected unit CP01 vector"
    );
    Ok(values)
}

#[cfg(feature = "discord-hearing")]
use mary::models::campplus::diarize::Embedding;

/// All readable, active CAM++ prototypes grouped by Relations identity.
#[cfg(feature = "discord-hearing")]
#[derive(Default)]
pub struct LoadedCampPlusBank {
    people: std::collections::BTreeMap<Id, Vec<(Embedding, f64)>>,
}

#[cfg(feature = "discord-hearing")]
impl LoadedCampPlusBank {
    /// Number of distinct people with a usable prototype.
    pub fn len(&self) -> usize {
        self.people.len()
    }

    pub fn is_empty(&self) -> bool {
        self.people.is_empty()
    }

    /// Each head has its own cutoff. Only the strongest passing head per
    /// person competes for first and second place. Abstain on a tied identity.
    pub fn identify(&self, clip: &Embedding) -> Option<(Id, f32, Option<f32>)> {
        let mut best = None;
        let mut runner_up = None;
        for (&person, heads) in &self.people {
            let Some(score) = heads
                .iter()
                .filter_map(|(center, cutoff)| {
                    let score = center.cosine(clip);
                    (f64::from(score) >= *cutoff).then_some(score)
                })
                .max_by(f32::total_cmp)
            else {
                continue;
            };
            if best.is_none_or(|(_, top)| score > top) {
                runner_up = best.map(|(_, top)| top);
                best = Some((person, score));
            } else if runner_up.is_none_or(|second| score > second) {
                runner_up = Some(score);
            }
        }
        let (person, score) = best?;
        (runner_up != Some(score)).then_some((person, score, runner_up.map(|s| score - s)))
    }
}

#[cfg(feature = "discord-hearing")]
impl Voice {
    /// Read stored Rank9 facts only in one snapshot. Do not decode raw
    /// residual foundations, fetch Voxtral payloads, or build attachments on
    /// the audio path.
    pub fn load_campplus_bank(&self) -> Result<Noted<LoadedCampPlusBank>> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = self.storage.open_collection_read_as(
                writer.store(),
                COLLECTION_SCOPE_ID,
                &node,
                runtime,
            )?;
            let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            let (facts, unread) = match crate::storage::stored_canonical_facts(&reader, source)? {
                Some(attached) => (
                    attached.view::<crate::storage::FactArchive>()?,
                    attached.residual().clone(),
                ),
                None => (crate::storage::empty_facts()?, source.admitted(&reader)?),
            };
            let mut notes: Vec<_> = crate::storage::unread_foundations_note("Voice", &unread)
                .into_iter()
                .collect();
            let mut bank = LoadedCampPlusBank::default();
            let format = voice_model::text_handle(VOICEPRINT_FORMAT_CP01);
            for row in voice_model::active_voiceprint_rows(&facts) {
                if row.format != format {
                    continue;
                }
                let decode = || -> Result<Embedding> {
                    let bytes: anybytes::Bytes = reader.get(row.data)?;
                    Embedding::new(&cp01_values(bytes.as_ref(), row.min_score)?)
                };
                match decode() {
                    Ok(center) => bank
                        .people
                        .entry(row.person)
                        .or_default()
                        .push((center, row.min_score)),
                    Err(err) => {
                        notes.push(format!("CP01 voiceprint {:X} skipped: {err:#}", row.id))
                    }
                }
            }
            Ok(Noted { value: bank, notes })
        })
    }
}

/// One active enrolled speaker voiceprint stored in the Voice collection.
#[derive(Clone, Debug, PartialEq)]
pub struct EnrolledVoiceprint {
    pub id: Id,
    pub person: Id,
    pub min_score: f64,
    pub format: String,
    pub data: Vec<u8>,
    pub created_at: (i128, i128),
}

#[cfg(feature = "discord-hearing")]
#[derive(Clone, Debug)]
struct EnrolledSpeakerModel {
    person: Id,
    label: String,
    voiceprint: mary::models::voxtral::voiceprint::SpeakerVoiceprint,
    min_score: f32,
}

/// Loaded open-set speaker bank ready for zero-extra-FLOP `Vox_L16` attribution.
///
/// When every enrolled person has a single settled `VP03` voiceprint and all
/// share one embedding dimension, [`Self::attribute_frames`] delegates straight
/// to [`mary::hear::ProsodyFrames::attribute_speaker`]. If concurrent maximal
/// heads exist for one person in an open world, each person's heads are scored
/// and collapsed to that person's strongest match before applying the same
/// NaN-fail-closed `min_score` and runner-up `min_margin` rules across distinct
/// people, so a person's concurrent heads never cancel each other out as an
/// ambiguous margin.
#[cfg(feature = "discord-hearing")]
#[derive(Clone, Debug)]
pub struct LoadedSpeakerBank {
    entries: Vec<EnrolledSpeakerModel>,
    settled_bank: Option<mary::models::voxtral::voiceprint::SpeakerBank>,
    labels: HashMap<String, (Id, String)>,
    distinct_people: usize,
}

#[cfg(feature = "discord-hearing")]
impl LoadedSpeakerBank {
    pub fn empty() -> Self {
        Self {
            entries: Vec::new(),
            settled_bank: None,
            labels: HashMap::new(),
            distinct_people: 0,
        }
    }

    pub fn from_enrolled(
        enrolled: Vec<(
            Id,
            String,
            mary::models::voxtral::voiceprint::SpeakerVoiceprint,
            f32,
        )>,
    ) -> Result<Self> {
        if enrolled.is_empty() {
            return Ok(Self::empty());
        }
        let dim = enrolled[0].2.dim();
        let mut entries = Vec::with_capacity(enrolled.len());
        let mut labels: HashMap<String, (Id, String)> = HashMap::new();
        let mut person_counts: HashMap<Id, usize> = HashMap::new();
        for (person, label, voiceprint, min_score) in enrolled {
            ensure!(
                voiceprint.dim() == dim,
                "voiceprint dim {} does not match bank dim {dim}",
                voiceprint.dim()
            );
            ensure!(
                min_score.is_finite(),
                "voiceprint min_score for {:X} must be finite",
                person
            );
            *person_counts.entry(person).or_insert(0) += 1;
            labels.insert(format!("{person:X}"), (person, label.clone()));
            entries.push(EnrolledSpeakerModel {
                person,
                label,
                voiceprint,
                min_score,
            });
        }
        let distinct_people = person_counts.len();
        let has_conflicts = person_counts.values().any(|&count| count > 1);
        let settled_bank = if !has_conflicts {
            let mut bank = mary::models::voxtral::voiceprint::SpeakerBank::new(dim)?;
            for entry in &entries {
                bank.push(
                    format!("{:X}", entry.person),
                    entry.voiceprint.clone(),
                    entry.min_score,
                )?;
            }
            Some(bank)
        } else {
            None
        };
        Ok(Self {
            entries,
            settled_bank,
            labels,
            distinct_people,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of distinct enrolled people in this bank.
    pub fn len(&self) -> usize {
        self.distinct_people
    }

    /// Embedding dimension of the enrolled voiceprints, if any.
    pub fn dim(&self) -> Option<usize> {
        self.entries.first().map(|entry| entry.voiceprint.dim())
    }

    /// Underlying conflict-free [`mary::models::voxtral::voiceprint::SpeakerBank`]
    /// when every enrolled person has a single active head.
    pub fn settled_bank(&self) -> Option<&mary::models::voxtral::voiceprint::SpeakerBank> {
        self.settled_bank.as_ref()
    }

    /// Resolve a bank speaker key (`{:X}` person ID) back to `(person_id, label)`.
    pub fn resolve_person(&self, speaker_key: &str) -> Option<(Id, String)> {
        self.labels.get(speaker_key).cloned()
    }

    /// Mean background frame vector across active enrolled voiceprints, used to
    /// center unknown-speaker cosine clustering in room diarization even when
    /// open-world concurrent heads exist for some people.
    pub fn reference_bg_mean(&self) -> Option<Vec<f32>> {
        if let Some(bank) = &self.settled_bank {
            return bank.reference_bg_mean();
        }
        let dim = self.dim()?;
        let mut sum = vec![0.0f64; dim];
        let mut count = 0usize;
        for entry in &self.entries {
            let bg = entry.voiceprint.frame_bg_mean();
            if bg.len() == dim {
                for (acc, &v) in sum.iter_mut().zip(bg.iter()) {
                    *acc += f64::from(v);
                }
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        let inv = 1.0 / (count as f64);
        Some(sum.into_iter().map(|v| (v * inv) as f32).collect())
    }

    /// Attribute captured `Vox_L16` frames against the enrolled speaker bank.
    pub fn attribute_frames(
        &self,
        frames: &mary::hear::ProsodyFrames,
        active: Option<&[bool]>,
        cfg: mary::models::voxtral::voiceprint::AttributionConfig,
    ) -> Result<crate::discord::SpeakerAttribution> {
        use crate::discord::{SpeakerAttribution, UnknownSpeakerReason};
        use mary::models::voxtral::voiceprint::{AttributionDecision, UnknownReason};

        if self.entries.is_empty() {
            return Ok(SpeakerAttribution::Unknown {
                reason: UnknownSpeakerReason::EmptyBank,
                best_score: None,
                margin: None,
            });
        }
        if let Some(bank) = &self.settled_bank {
            let decision = frames.attribute_speaker(bank, active, cfg)?;
            return Ok(match decision {
                AttributionDecision::Identified {
                    speaker,
                    score,
                    margin,
                    ..
                } => {
                    let (person, label) = self
                        .labels
                        .get(&speaker)
                        .cloned()
                        .context("SpeakerBank returned unknown speaker key")?;
                    SpeakerAttribution::Identified {
                        person,
                        label,
                        score: f64::from(score),
                        margin: margin.is_finite().then_some(f64::from(margin)),
                    }
                }
                AttributionDecision::Unknown {
                    top_score,
                    margin,
                    reason,
                    ..
                } => SpeakerAttribution::Unknown {
                    reason: match reason {
                        UnknownReason::EmptyBank => UnknownSpeakerReason::EmptyBank,
                        UnknownReason::BelowThreshold => UnknownSpeakerReason::BelowThreshold,
                        UnknownReason::AmbiguousMargin => UnknownSpeakerReason::AmbiguousMargin,
                    },
                    best_score: top_score.is_finite().then_some(f64::from(top_score)),
                    margin: margin.is_finite().then_some(f64::from(margin)),
                },
            });
        }

        // Open-world conflict path: multiple concurrent maximal voiceprints for
        // at least one person. Collapse each person to their strongest head
        // before applying the exact same NaN-fail-closed threshold & margin
        // contract across distinct people.
        let mut by_person: HashMap<Id, (f32, f32, String)> = HashMap::new();
        for entry in &self.entries {
            let sc = frames
                .score_voiceprint(&entry.voiceprint, active)?
                .top15_cos;
            by_person
                .entry(entry.person)
                .and_modify(|cur| {
                    if sc > cur.0 {
                        *cur = (sc, entry.min_score, entry.label.clone());
                    }
                })
                .or_insert_with(|| (sc, entry.min_score, entry.label.clone()));
        }
        let mut scored: Vec<(Id, f32, f32, String)> = by_person
            .into_iter()
            .map(|(person, (sc, min_score, label))| (person, sc, min_score, label))
            .collect();
        scored.sort_by(|a, b| a.0.cmp(&b.0));

        let mut best_idx = 0usize;
        let mut best_s = scored[0].1;
        let mut second_s = f32::NEG_INFINITY;
        for (idx, (_, s, _, _)) in scored.iter().enumerate().skip(1) {
            if *s > best_s {
                second_s = best_s;
                best_s = *s;
                best_idx = idx;
            } else if *s > second_s {
                second_s = *s;
            }
        }
        let (best_person, _, best_min, ref best_label) = scored[best_idx];
        let runner_up = (scored.len() >= 2).then_some(second_s);
        let margin = runner_up.map_or(f32::INFINITY, |r| best_s - r);
        if !(best_s >= best_min) {
            return Ok(SpeakerAttribution::Unknown {
                reason: UnknownSpeakerReason::BelowThreshold,
                best_score: best_s.is_finite().then_some(f64::from(best_s)),
                margin: margin.is_finite().then_some(f64::from(margin)),
            });
        }
        if let Some(r) = runner_up {
            if !(best_s - r >= cfg.min_margin) {
                return Ok(SpeakerAttribution::Unknown {
                    reason: UnknownSpeakerReason::AmbiguousMargin,
                    best_score: best_s.is_finite().then_some(f64::from(best_s)),
                    margin: (best_s - r).is_finite().then_some(f64::from(best_s - r)),
                });
            }
        }
        Ok(SpeakerAttribution::Identified {
            person: best_person,
            label: best_label.clone(),
            score: f64::from(best_s),
            margin: margin.is_finite().then_some(f64::from(margin)),
        })
    }
}
impl RouteReceipt {
    pub fn emit(&self, out: &mut crate::out::Out<'_>) -> Result<()> {
        for pattern in &self.ignored_private_patterns {
            out.line(format!(
                "warning: {pattern:?} is not classified private and cannot route say to a speaker"
            ))?;
        }
        out.line(format!(
            "{} policy set: {}",
            self.policy.channel.name(),
            self.policy.devices.join(" → ")
        ))
    }
}
#[derive(Clone, Debug)]
pub struct Voice {
    storage: crate::storage::Storage,
}
impl Voice {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self { storage }
    }
    fn storage(&self) -> VoiceStorage<'_> {
        VoiceStorage {
            storage: &self.storage,
        }
    }

    pub(crate) fn storage_handle(&self) -> &crate::storage::Storage {
        &self.storage
    }

    /// Resolve a speaker selector (active Relations label, alias, or 32-hex ID)
    /// into its canonical person anchor ID and display label. Refuses ambiguous,
    /// missing, or (unless `allow_retired`) retired Relations entries. In a
    /// routed workspace that omits the Relations role, an explicit 32-hex ID is
    /// still accepted directly.
    pub fn resolve_voiceprint_person(
        &self,
        selector: &str,
        allow_retired: bool,
    ) -> Result<(Id, Option<String>)> {
        let trimmed = selector.trim();
        ensure!(!trimmed.is_empty(), "person selector must not be empty");
        let relations_routed = self
            .storage
            .collection_routes()
            .is_none_or(|routes| routes.contains_key(&crate::schemas::relations::DEFAULT_SCOPE_ID));
        if !relations_routed {
            let id = Id::from_hex(trimmed).with_context(|| {
                format!(
                    "Relations role is not configured in this workspace; pass a 32-hex person ID instead of {trimmed:?}"
                )
            })?;
            return Ok((id, None));
        }
        let relations = crate::relations::Relations::with_storage(self.storage.clone());
        let state = relations
            .person_state(trimmed)?
            .ok_or_else(|| anyhow::anyhow!("no person matches {trimmed:?} in Relations"))?;
        if !allow_retired && state.retired {
            bail!(
                "person {trimmed:?} ({:x}) is retired in Relations",
                state.person
            );
        }
        let label = relations
            .label(state.person)
            .ok()
            .filter(|l| !l.trim().is_empty());
        Ok((state.person, label))
    }
    /// Every channel's policy, for display, read over what is here: a newer
    /// route set held in a foundation that could not be loaded would be
    /// missed, so the notes name each such foundation.
    pub fn routes(&self) -> Result<Noted<Vec<RoutePolicy>>> {
        self.storage().with_session(false, |session| {
            let policies = [Channel::Say, Channel::Shout]
                .into_iter()
                .map(|channel| {
                    Ok(RoutePolicy {
                        channel,
                        devices: load_route(&session.reader, &session.facts, channel.name())?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Noted {
                value: policies,
                notes: session.notes.clone(),
            })
        })
    }
    /// The policy speech is played through, read completely: an older
    /// generation, or the defaults, standing in for a newer set that is away
    /// would play through a device the newer one excluded.
    pub fn route(&self, channel: Channel) -> Result<Vec<String>> {
        self.storage().with_session(true, |session| {
            load_route(&session.reader, &session.facts, channel.name())
        })
    }
    /// A whole new generation: written over what is here, since it replaces
    /// by its time and not by the heads it saw.
    pub fn set_route(&self, channel: Channel, devices: &[String]) -> Result<RouteReceipt> {
        validate_devices(devices)?;
        self.storage().with_session(false, |session| {
            store_route(session, channel.name(), devices)
        })?;
        Ok(RouteReceipt {
            policy: RoutePolicy {
                channel,
                devices: devices.to_vec(),
            },
            ignored_private_patterns: if channel == Channel::Say {
                devices
                    .iter()
                    .filter(|name| classify(name) != DeviceClass::Private)
                    .cloned()
                    .collect()
            } else {
                Vec::new()
            },
        })
    }
    /// Record one already-completed attempt, without playing or synthesizing.
    /// Callers provide the actual disposition in the commit description.
    pub fn record(
        &self,
        channel: Channel,
        text: &str,
        audio: Option<Vec<u8>>,
        description: &'static str,
    ) -> Result<Id> {
        validate_text(text)?;
        let at = clock::point_now()?;
        let fragment = voice_model::utterance_fragment(channel.name(), text, audio, at)?;
        let id = fragment.root().context("Voice utterance has no root")?;
        self.storage().with_session(false, move |session| {
            session.commit(fragment, description)?;
            Ok(id)
        })
    }
    /// Enroll or update a Relations person's speaker voiceprint in the Voice
    /// collection, superseding prior heads of the same format for that person.
    /// Reads with `complete = true` so a missing foundation never
    /// silently forks the person's chain.
    pub fn enroll_voiceprint(
        &self,
        person: Id,
        data: Vec<u8>,
        min_score: f64,
        format: &str,
    ) -> Result<Id> {
        ensure!(min_score.is_finite(), "voiceprint min_score must be finite");
        ensure!(
            !format.trim().is_empty(),
            "voiceprint format must not be empty"
        );
        if format == voice_model::VOICEPRINT_FORMAT_VP03 {
            voice_model::validate_vp03_bytes(&data)?;
        }
        let format_owned = format.to_owned();
        self.storage().with_session(true, move |session| {
            // Keep other encoders' prototypes. Retirement records have no
            // format and remain predecessors of any subsequent enrollment.
            let mut heads = voice_model::voiceprint_head_ids(&session.facts, person);
            let format_handle = voice_model::text_handle(&format_owned);
            heads.retain(|&head| {
                use crate::schemas::voice::voiceprint;
                !find!(
                    other: voice_model::TextHandle,
                    pattern!(&session.facts, [{ head @ voiceprint::format: ?other }])
                )
                .any(|other| other != format_handle)
            });
            let fragment = voice_model::voiceprint_fragment(
                person,
                data,
                min_score,
                &format_owned,
                &heads,
                now_tai()?,
            )?;
            let id = fragment.root().context("Voice voiceprint has no root")?;
            session.commit(fragment, "voice voiceprint enroll")?;
            Ok(id)
        })
    }
    /// Monotonically retire a Relations person's active speaker voiceprint
    /// heads. Returns `Ok(None)` when no active voiceprint exists for `person`.
    pub fn retire_voiceprint(&self, person: Id) -> Result<Option<Id>> {
        self.storage().with_session(true, move |session| {
            let active = voice_model::active_voiceprint_rows(&session.facts)
                .into_iter()
                .any(|row| row.person == person);
            if !active {
                return Ok(None);
            }
            let heads = voice_model::voiceprint_head_ids(&session.facts, person);
            let fragment = voice_model::voiceprint_retire_fragment(person, &heads, now_tai()?)?;
            let id = fragment
                .root()
                .context("Voice voiceprint retire has no root")?;
            session.commit(fragment, "voice voiceprint retire")?;
            Ok(Some(id))
        })
    }
    /// List all causally maximal active (unretired) enrolled voiceprints.
    /// Open-world read: foundations or payloads that cannot be loaded are
    /// reported in `notes` rather than hiding resident voiceprints.
    pub fn voiceprints(&self) -> Result<Noted<Vec<EnrolledVoiceprint>>> {
        self.storage().with_session(false, |session| {
            let mut notes = session.notes.clone();
            let mut enrolled = Vec::new();
            for row in voice_model::active_voiceprint_rows(&session.facts) {
                let format = match session.reader.get::<anybytes::View<str>, _>(row.format) {
                    Ok(format) => format.to_string(),
                    Err(error) => {
                        notes.push(format!(
                            "Voice voiceprint {:X} format could not be read: {error:#}",
                            row.id
                        ));
                        continue;
                    }
                };
                let data = match session.reader.get::<anybytes::Bytes, _>(row.data) {
                    Ok(data) => data.as_ref().to_vec(),
                    Err(error) => {
                        notes.push(format!(
                            "Voice voiceprint {:X} data could not be read: {error:#}",
                            row.id
                        ));
                        continue;
                    }
                };
                enrolled.push(EnrolledVoiceprint {
                    id: row.id,
                    person: row.person,
                    min_score: row.min_score,
                    format,
                    data,
                    created_at: row.created_at,
                });
            }
            Ok(Noted {
                value: enrolled,
                notes,
            })
        })
    }
    /// Load every valid active `VP03` speaker voiceprint into a
    /// [`LoadedSpeakerBank`] for live hearing, resolving human-readable labels
    /// from `Relations` when available (falling back to the short person ID).
    #[cfg(feature = "discord-hearing")]
    pub fn load_speaker_bank(&self) -> Result<Noted<LoadedSpeakerBank>> {
        let noted = self.voiceprints()?;
        let mut notes = noted.notes;
        let relations = crate::relations::Relations::with_storage(self.storage.clone());
        let mut decoded = Vec::new();
        let mut expected_dim: Option<usize> = None;
        for entry in noted.value {
            if entry.format != voice_model::VOICEPRINT_FORMAT_VP03 {
                continue;
            }
            let voiceprint =
                match mary::models::voxtral::voiceprint::SpeakerVoiceprint::from_le_bytes(
                    &entry.data,
                ) {
                    Ok(vp) => vp,
                    Err(error) => {
                        notes.push(format!(
                            "Voice voiceprint {:X} for person {:X} is invalid VP03: {error:#}",
                            entry.id, entry.person
                        ));
                        continue;
                    }
                };
            if let Some(dim) = expected_dim {
                if voiceprint.dim() != dim {
                    notes.push(format!(
                        "Voice voiceprint {:X} dim {} does not match bank dim {dim}; skipped",
                        entry.id,
                        voiceprint.dim()
                    ));
                    continue;
                }
            } else {
                expected_dim = Some(voiceprint.dim());
            }
            let min_score = entry.min_score as f32;
            if !min_score.is_finite() {
                notes.push(format!(
                    "Voice voiceprint {:X} min_score is non-finite in f32; skipped",
                    entry.id
                ));
                continue;
            }
            let label = relations
                .label(entry.person)
                .ok()
                .filter(|label| !label.trim().is_empty())
                .unwrap_or_else(|| format!("{:x}", entry.person)[..8].to_owned());
            decoded.push((entry.person, label, voiceprint, min_score));
        }
        let bank = LoadedSpeakerBank::from_enrolled(decoded)?;
        Ok(Noted { value: bank, notes })
    }
}
pub fn validate_text(text: &str) -> Result<()> {
    anyhow::ensure!(!text.trim().is_empty(), "voice text must not be empty");
    Ok(())
}
pub fn validate_devices(devices: &[String]) -> Result<()> {
    anyhow::ensure!(
        !devices.is_empty(),
        "a route needs at least one device pattern"
    );
    anyhow::ensure!(
        devices.iter().all(|name| !name.trim().is_empty()),
        "device patterns must not be empty"
    );
    Ok(())
}
fn now_tai() -> Result<Inline<inlineencodings::NsTAIInterval>> {
    clock::point_now()
}

// ── native collection persistence ─────────────────────────────────────────

#[derive(Clone, Copy)]
struct VoiceStorage<'a> {
    storage: &'a crate::storage::Storage,
}

struct VoiceSession<'a, 'b> {
    writer: &'a mut Authored<'b>,
    runtime: &'a std::sync::Arc<tokio::runtime::Runtime>,
    collection: Collection<SimpleArchive>,
    facts: FactArchive,
    reader: AcquiringReader<FacultySnapshot>,
    /// What a read over what is here could not load.
    notes: Vec<String>,
}

impl VoiceSession<'_, '_> {
    fn commit(&mut self, mut fragment: Fragment, description: &'static str) -> Result<Commit> {
        voice_model::validate_staged_payloads(&mut fragment)?;
        fragment.describe_with(entity! { metadata::description: description });
        let commit = self
            .writer
            .commit_command(
                self.collection,
                fragment,
                "Voice",
                "voice route show",
                self.runtime,
            )
            .context("commit Voice fragment")?;
        self.writer
            .ensure_downstream(self.collection)
            .context("Voice facts were committed, but ensuring their derived views failed")?;
        Ok(commit)
    }
}

impl VoiceStorage<'_> {
    /// One session over the maintained facts. `complete` refuses a read that
    /// could not load every foundation; otherwise the session's notes name
    /// the ones it could not.
    fn with_session<T>(
        &self,
        complete: bool,
        operation: impl FnOnce(&mut VoiceSession<'_, '_>) -> Result<T>,
    ) -> Result<T> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = self.storage.open_collection_read_as(
                writer.store(),
                COLLECTION_SCOPE_ID,
                &node,
                runtime,
            )?;
            let (_maintained_succinct, maintained_rank9) =
                crate::storage::attach_fact_indexes(writer.store(), collection)?;
            let store_snapshot = AcquiringReader::new(
                writer
                    .store()
                    .snapshot()
                    .context("freeze Voice fact collection")?,
                runtime.clone(),
            );
            let mut notes = Vec::new();
            let facts = if complete {
                crate::storage::acquire_facts(&store_snapshot, maintained_rank9)
            } else {
                crate::storage::acquire_facts_noted(
                    &store_snapshot,
                    maintained_rank9,
                    "Voice",
                    &mut notes,
                )
            }
            .context("read maintained Voice fact collection")?;
            operation(&mut VoiceSession {
                writer,
                runtime,
                collection,
                facts,
                reader: store_snapshot,
                notes,
            })
        })
    }
}

/// Read a channel's routing policy from the pile. Each `voice route set` writes
/// a whole GENERATION of entries sharing one `metadata::updated_at`; the policy
/// is the LATEST generation only (a set replaces, it doesn't accumulate).
/// Exact timestamp ties are unioned. Falls back to the baked-in defaults when
/// the live projection holds no policy for the channel.
fn load_route<R: BlobStoreGet, P: TriblePattern>(
    reader: &R,
    space: &P,
    channel: &str,
) -> Result<Vec<String>> {
    // (set-generation key, priority, device) for this channel. A device whose
    // text this reader does not hold is not part of the projection.
    let rows: Vec<(i128, u64, String)> = voice_model::route_rows(space, channel)
        .into_iter()
        .filter_map(|row| {
            let device: anybytes::View<str> = reader.get(row.device).ok()?;
            Some((row.updated_at.0, row.priority, device.to_string()))
        })
        .collect();
    let Some(latest_gen) = rows.iter().map(|(k, _, _)| *k).max() else {
        let defaults = match channel {
            CHANNEL_SAY => DEFAULT_SAY_DEVICES,
            _ => DEFAULT_SHOUT_DEVICES,
        };
        return Ok(defaults.iter().map(|s| s.to_string()).collect());
    };
    let mut entries: Vec<(u64, String)> = rows
        .into_iter()
        .filter(|(k, _, _)| *k == latest_gen)
        .map(|(_, p, d)| (p, d))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(entries.into_iter().map(|(_, d)| d).collect())
}

fn route_set_fragment(
    channel: &str,
    devices: &[String],
    set_time: Inline<inlineencodings::NsTAIInterval>,
) -> Fragment {
    let mut generation = Fragment::empty();
    for (i, dev) in devices.iter().enumerate() {
        let prio: U256 = (i as u64).to_inline();
        generation += voice_model::route_record(channel, dev, prio, set_time);
    }
    generation
}

fn store_route(
    session: &mut VoiceSession<'_, '_>,
    channel: &str,
    devices: &[String],
) -> Result<()> {
    let generation = route_set_fragment(channel, devices, now_tai()?);
    session.commit(generation, "voice route set")?;
    Ok(())
}

/// Voxtral encoder sample rate (`16 kHz` mono) used for `Vox_L16` voiceprint fitting.
#[cfg(feature = "discord-hearing")]
pub const VOICEPRINT_SAMPLE_RATE: usize = 16_000;

/// Voxtral `Vox_L16` encoder frame stride (`80 ms` = `1,280` samples at `16 kHz`).
#[cfg(feature = "discord-hearing")]
pub const VOICEPRINT_SAMPLES_PER_FRAME: usize = 1_280;

/// Relative active-frame RMS cutoff matching Agy's verified living-room voiceprint studies.
#[cfg(feature = "discord-hearing")]
pub const VOICEPRINT_ACTIVE_RMS_THRESHOLD: f32 = 0.15;

/// Default shrinkage-LDA regularization fraction (`alpha = 0.25 * mean_diag`).
#[cfg(feature = "discord-hearing")]
pub const VOICEPRINT_DEFAULT_SHRINK_FRAC: f64 = 0.25;

/// Default conjugate-gradient iteration budget for `fit_discriminative_voiceprint`.
#[cfg(feature = "discord-hearing")]
pub const VOICEPRINT_DEFAULT_CG_ITERS: usize = 60;

/// Summary statistics from fitting one `VP03` speaker voiceprint from audio clips.
#[cfg(feature = "discord-hearing")]
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceprintFitStats {
    pub dim: usize,
    pub positive_clips: usize,
    pub background_speech_clips: usize,
    pub background_nonspeech_clips: usize,
    pub augmented_positive_clips: usize,
    pub augmented_background_clips: usize,
    pub living_room_augmented: bool,
    pub discriminative: bool,
    pub bytes: usize,
}

/// Complete receipt from fitting and committing a `VP03` voiceprint into `Voice`.
#[cfg(feature = "discord-hearing")]
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceprintEnrollmentSummary {
    pub voiceprint_id: Id,
    pub person: Id,
    pub min_score: f64,
    pub stats: VoiceprintFitStats,
}

/// Decode RIFF/WAVE bytes into finite `16 kHz` mono `f32` samples using the
/// same `prosody::decode_wav` + `rodio` resampler path as `discord/hearing.rs`.
#[cfg(feature = "discord-hearing")]
pub fn decode_wav_16k_mono(bytes: &[u8]) -> Result<Vec<f32>> {
    use std::num::NonZero;
    let clip = crate::hear::prosody::decode_wav(bytes)?;
    ensure!(clip.rate > 0, "WAV clip has zero sample rate");
    ensure!(!clip.samples.is_empty(), "WAV clip has zero samples");
    ensure!(
        clip.samples.iter().all(|s| s.is_finite()),
        "WAV clip contains non-finite samples"
    );
    if clip.rate as usize == VOICEPRINT_SAMPLE_RATE {
        return Ok(clip.samples);
    }
    let mono = NonZero::new(1).expect("one channel");
    let src_rate = NonZero::new(clip.rate).expect("positive source rate");
    let dst_rate = NonZero::new(VOICEPRINT_SAMPLE_RATE as u32).expect("16 kHz");
    let source = rodio::buffer::SamplesBuffer::new(mono, src_rate, clip.samples);
    let resampled: Vec<f32> =
        rodio::source::UniformSourceIterator::new(source, mono, dst_rate).collect();
    ensure!(!resampled.is_empty(), "resampled WAV clip is empty");
    Ok(resampled)
}

/// Fit a canonical `VP03` speaker voiceprint from `16 kHz` mono PCM clips using
/// Agy's verified living-room RIR + 2-voice overlap augmentation and shrinkage-LDA
/// (or positive-only `VoiceprintAccumulator` when no background clips are supplied).
///
/// `extract_frames` maps one `16 kHz` mono clip to `(frames, count, dim)` (e.g.,
/// encoder-only `Vox_L16` activations with zero sampled tokens).
#[cfg(feature = "discord-hearing")]
pub fn fit_voiceprint_from_clips<F>(
    positive_clips: &[Vec<f32>],
    background_speech: &[Vec<f32>],
    background_nonspeech: &[Vec<f32>],
    living_room_augment: bool,
    mut extract_frames: F,
) -> Result<(Vec<u8>, VoiceprintFitStats)>
where
    F: FnMut(&[f32]) -> Result<(Vec<f32>, usize, usize)>,
{
    use mary::models::voxtral::voiceprint::{
        active_frame_mask, augment_living_room_enrollment, fit_discriminative_voiceprint,
        VoiceprintAccumulator,
    };

    ensure!(
        !positive_clips.is_empty(),
        "voiceprint fitting requires at least one positive audio clip"
    );
    let (pos_pcms, bg_pcms) = if living_room_augment {
        ensure!(
            background_speech.len() >= 2,
            "living-room voiceprint augmentation requires at least 2 background speech clips"
        );
        augment_living_room_enrollment(
            positive_clips,
            background_speech,
            background_nonspeech,
            VOICEPRINT_SAMPLE_RATE,
        )?
    } else {
        let mut bg = Vec::with_capacity(background_speech.len() + background_nonspeech.len());
        bg.extend(background_speech.iter().cloned());
        bg.extend(background_nonspeech.iter().cloned());
        (positive_clips.to_vec(), bg)
    };

    let mut dim_opt: Option<usize> = None;
    let mut extract_batch =
        |pcms: &[Vec<f32>], label: &str| -> Result<Vec<(Vec<f32>, usize, Vec<bool>)>> {
            let mut out = Vec::with_capacity(pcms.len());
            for (idx, pcm) in pcms.iter().enumerate() {
                ensure!(!pcm.is_empty(), "{label} clip {idx} is empty");
                let (frames, count, dim) = extract_frames(pcm)
                    .with_context(|| format!("extract encoder frames for {label} clip {idx}"))?;
                ensure!(
                    dim > 0 && count > 0,
                    "{label} clip {idx} yielded zero frames"
                );
                ensure!(
                    frames.len() == count * dim,
                    "{label} clip {idx} frame length {} != {count} * {dim}",
                    frames.len()
                );
                if let Some(prev) = dim_opt {
                    ensure!(
                        prev == dim,
                        "{label} clip {idx} dim {dim} does not match earlier dim {prev}"
                    );
                } else {
                    dim_opt = Some(dim);
                }
                let mask = active_frame_mask(
                    pcm,
                    count,
                    VOICEPRINT_SAMPLES_PER_FRAME,
                    VOICEPRINT_ACTIVE_RMS_THRESHOLD,
                );
                out.push((frames, count, mask));
            }
            Ok(out)
        };

    let pos_extracted = extract_batch(&pos_pcms, "positive")?;
    let bg_extracted = extract_batch(&bg_pcms, "background")?;
    let dim = dim_opt.context("no encoder frames extracted")?;

    let discriminative = !bg_extracted.is_empty();
    let voiceprint = if discriminative {
        let pos_refs: Vec<(&[f32], usize, Option<&[bool]>)> = pos_extracted
            .iter()
            .map(|(f, c, m)| (f.as_slice(), *c, Some(m.as_slice())))
            .collect();
        let bg_refs: Vec<(&[f32], usize, Option<&[bool]>)> = bg_extracted
            .iter()
            .map(|(f, c, m)| (f.as_slice(), *c, Some(m.as_slice())))
            .collect();
        fit_discriminative_voiceprint(
            &pos_refs,
            &bg_refs,
            dim,
            VOICEPRINT_DEFAULT_SHRINK_FRAC,
            VOICEPRINT_DEFAULT_CG_ITERS,
        )?
    } else {
        let mut acc = VoiceprintAccumulator::new(dim)?;
        for (frames, count, mask) in &pos_extracted {
            acc.observe(frames, *count, Some(mask.as_slice()))?;
        }
        acc.finish()?
    };

    let bytes = voiceprint.to_le_bytes();
    voice_model::validate_vp03_bytes(&bytes)?;
    let stats = VoiceprintFitStats {
        dim,
        positive_clips: positive_clips.len(),
        background_speech_clips: background_speech.len(),
        background_nonspeech_clips: background_nonspeech.len(),
        augmented_positive_clips: pos_pcms.len(),
        augmented_background_clips: bg_pcms.len(),
        living_room_augmented: living_room_augment,
        discriminative,
        bytes: bytes.len(),
    };
    Ok((bytes, stats))
}

/// Result of fitting, calibrating on held-out clips, and enrolling a `VP03` voiceprint.
#[cfg(feature = "discord-hearing")]
#[derive(Clone, Debug, PartialEq)]
pub struct CalibratedVoiceprintEnrollment {
    pub summary: VoiceprintEnrollmentSummary,
    pub calibration: mary::models::voxtral::voiceprint::VoiceprintCalibration,
}

/// Fit a `VP03` speaker voiceprint from training clips and calibrate its
/// open-set `min_score` threshold on disjoint held-out positive and negative
/// calibration clips (`Frozen_Mid`: `0.5 * (max(calib_neg) + quantile(calib_pos, pos_quantile))`).
#[cfg(feature = "discord-hearing")]
#[allow(clippy::too_many_arguments)]
pub fn fit_and_calibrate_voiceprint_from_clips<F>(
    train_positive: &[Vec<f32>],
    train_background_speech: &[Vec<f32>],
    train_background_nonspeech: &[Vec<f32>],
    calib_positive: &[Vec<f32>],
    calib_negative: &[Vec<f32>],
    living_room_augment: bool,
    pos_quantile: f32,
    mut extract_frames: F,
) -> Result<(
    Vec<u8>,
    VoiceprintFitStats,
    mary::models::voxtral::voiceprint::VoiceprintCalibration,
)>
where
    F: FnMut(&[f32]) -> Result<(Vec<f32>, usize, usize)>,
{
    use mary::models::voxtral::voiceprint::{
        active_frame_mask, calibrate_voiceprint_threshold, SpeakerVoiceprint,
    };

    ensure!(
        !calib_positive.is_empty(),
        "voiceprint calibration requires at least one held-out positive clip"
    );
    ensure!(
        !calib_negative.is_empty(),
        "voiceprint calibration requires at least one held-out negative clip"
    );

    let (bytes, stats) = fit_voiceprint_from_clips(
        train_positive,
        train_background_speech,
        train_background_nonspeech,
        living_room_augment,
        &mut extract_frames,
    )?;
    let vp = SpeakerVoiceprint::from_le_bytes(&bytes)?;

    let mut extract_calib =
        |clips: &[Vec<f32>], label: &str| -> Result<Vec<(Vec<f32>, usize, Vec<bool>)>> {
            let mut out = Vec::with_capacity(clips.len());
            for (idx, pcm) in clips.iter().enumerate() {
                ensure!(!pcm.is_empty(), "{label} clip {idx} is empty");
                let (frames, count, dim) = extract_frames(pcm)
                    .with_context(|| format!("extract encoder frames for {label} clip {idx}"))?;
                ensure!(
                    dim == stats.dim,
                    "{label} clip {idx} dim {dim} != {}",
                    stats.dim
                );
                ensure!(
                    count > 0 && frames.len() == count * dim,
                    "{label} clip {idx} invalid frame shape"
                );
                let mask = active_frame_mask(
                    pcm,
                    count,
                    VOICEPRINT_SAMPLES_PER_FRAME,
                    VOICEPRINT_ACTIVE_RMS_THRESHOLD,
                );
                out.push((frames, count, mask));
            }
            Ok(out)
        };

    let pos_cal = extract_calib(calib_positive, "calib_positive")?;
    let neg_cal = extract_calib(calib_negative, "calib_negative")?;
    let pos_refs: Vec<(&[f32], usize, Option<&[bool]>)> = pos_cal
        .iter()
        .map(|(f, c, m)| (f.as_slice(), *c, Some(m.as_slice())))
        .collect();
    let neg_refs: Vec<(&[f32], usize, Option<&[bool]>)> = neg_cal
        .iter()
        .map(|(f, c, m)| (f.as_slice(), *c, Some(m.as_slice())))
        .collect();
    let calibration = calibrate_voiceprint_threshold(&vp, &pos_refs, &neg_refs, pos_quantile)?;
    Ok((bytes, stats, calibration))
}

/// Fit and calibrate a `VP03` speaker voiceprint using a resident
/// [`mary::hear::Ears`] encoder (`Ears::encode_prosody_frames` — exact 31-step
/// live silence prefix, zero LM decoder steps, zero sampled tokens).
#[cfg(feature = "discord-hearing")]
#[allow(clippy::too_many_arguments)]
pub fn fit_and_calibrate_voiceprint_with_ears(
    ears: &mary::hear::Ears,
    train_positive: &[Vec<f32>],
    train_background_speech: &[Vec<f32>],
    train_background_nonspeech: &[Vec<f32>],
    calib_positive: &[Vec<f32>],
    calib_negative: &[Vec<f32>],
    living_room_augment: bool,
    pos_quantile: f32,
) -> Result<(
    Vec<u8>,
    VoiceprintFitStats,
    mary::models::voxtral::voiceprint::VoiceprintCalibration,
)> {
    fit_and_calibrate_voiceprint_from_clips(
        train_positive,
        train_background_speech,
        train_background_nonspeech,
        calib_positive,
        calib_negative,
        living_room_augment,
        pos_quantile,
        |pcm| {
            let pf = ears.encode_prosody_frames(pcm);
            Ok((pf.frames, pf.count, pf.dim))
        },
    )
}

#[cfg(feature = "discord-hearing")]
impl Voice {
    /// Fit a `VP03` speaker voiceprint from `16 kHz` mono PCM clips (optionally
    /// with living-room RIR + 2-voice overlap augmentation) and enroll it into
    /// the `Voice` collection for `person`.
    #[allow(clippy::too_many_arguments)]
    pub fn enroll_voiceprint_from_clips<F>(
        &self,
        person: Id,
        positive_clips: &[Vec<f32>],
        background_speech: &[Vec<f32>],
        background_nonspeech: &[Vec<f32>],
        living_room_augment: bool,
        min_score: f64,
        extract_frames: F,
    ) -> Result<VoiceprintEnrollmentSummary>
    where
        F: FnMut(&[f32]) -> Result<(Vec<f32>, usize, usize)>,
    {
        let (bytes, stats) = fit_voiceprint_from_clips(
            positive_clips,
            background_speech,
            background_nonspeech,
            living_room_augment,
            extract_frames,
        )?;
        let voiceprint_id = self.enroll_voiceprint(
            person,
            bytes,
            min_score,
            voice_model::VOICEPRINT_FORMAT_VP03,
        )?;
        Ok(VoiceprintEnrollmentSummary {
            voiceprint_id,
            person,
            min_score,
            stats,
        })
    }

    /// Fit a `VP03` voiceprint, calibrate `min_score` on disjoint held-out
    /// clips, verify clean positive/negative separation (`validate_separated()`),
    /// and enroll it into the `Voice` collection for `person`.
    #[allow(clippy::too_many_arguments)]
    pub fn enroll_calibrated_voiceprint_from_clips<F>(
        &self,
        person: Id,
        train_positive: &[Vec<f32>],
        train_background_speech: &[Vec<f32>],
        train_background_nonspeech: &[Vec<f32>],
        calib_positive: &[Vec<f32>],
        calib_negative: &[Vec<f32>],
        living_room_augment: bool,
        pos_quantile: f32,
        extract_frames: F,
    ) -> Result<CalibratedVoiceprintEnrollment>
    where
        F: FnMut(&[f32]) -> Result<(Vec<f32>, usize, usize)>,
    {
        let (bytes, stats, calibration) = fit_and_calibrate_voiceprint_from_clips(
            train_positive,
            train_background_speech,
            train_background_nonspeech,
            calib_positive,
            calib_negative,
            living_room_augment,
            pos_quantile,
            extract_frames,
        )?;
        calibration.validate_separated()?;
        let min_score = f64::from(calibration.min_score);
        let voiceprint_id = self.enroll_voiceprint(
            person,
            bytes,
            min_score,
            voice_model::VOICEPRINT_FORMAT_VP03,
        )?;
        Ok(CalibratedVoiceprintEnrollment {
            summary: VoiceprintEnrollmentSummary {
                voiceprint_id,
                person,
                min_score,
                stats,
            },
            calibration,
        })
    }

    /// Fit, calibrate, and enroll a `VP03` voiceprint directly through the live
    /// resident [`mary::hear::Ears`] encoder (zero sampled tokens).
    #[allow(clippy::too_many_arguments)]
    pub fn enroll_voiceprint_from_clips_with_ears(
        &self,
        person: Id,
        ears: &mary::hear::Ears,
        train_positive: &[Vec<f32>],
        train_background_speech: &[Vec<f32>],
        train_background_nonspeech: &[Vec<f32>],
        calib_positive: &[Vec<f32>],
        calib_negative: &[Vec<f32>],
        living_room_augment: bool,
        pos_quantile: f32,
    ) -> Result<CalibratedVoiceprintEnrollment> {
        self.enroll_calibrated_voiceprint_from_clips(
            person,
            train_positive,
            train_background_speech,
            train_background_nonspeech,
            calib_positive,
            calib_negative,
            living_room_augment,
            pos_quantile,
            |pcm| {
                let pf = ears.encode_prosody_frames(pcm);
                Ok((pf.frames, pf.count, pf.dim))
            },
        )
    }
}

// ── tests: device resolution + the privacy invariant (no audio is played) ──
#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::FactView;
    use crate::voice::routing::*;
    use crate::voice::synthesis::{estimate_audio_secs, prebuffer_target_secs};

    use std::fs::File;
    use triblespace::core::repo::BlobStoreGet;

    use crate::schemas::voice::{utterance, KIND_UTTERANCE};
    use crate::storage::{discover_target, initialize_signer};

    fn dev(name: &str, default: bool) -> AudioDevice {
        AudioDevice {
            name: name.to_string(),
            is_default_output: default,
        }
    }

    fn prefs(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    fn ladder(routed: Routed) -> Vec<String> {
        match routed {
            Routed::Devices(l) => l,
            other => panic!("expected a device ladder, got: {}", other.describe()),
        }
    }

    #[test]
    fn native_storage_uses_fixed_descriptor_and_atomic_voice_commits() {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("voice.pile");
        let key = directory.path().join("voice.key");
        File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let storage = VoiceStorage {
            storage: &crate::storage::Storage::new(pile.clone(), Some(key.clone())),
        };

        let route = vec!["AirPods Max".to_owned(), "AirPods Pro".to_owned()];
        storage
            .with_session(false, |session| store_route(session, CHANNEL_SAY, &route))
            .unwrap();
        let wav = directory.path().join("utterance.wav");
        std::fs::write(&wav, b"synthetic wav bytes").unwrap();
        storage
            .with_session(true, |session| {
                session.commit(
                    voice_model::utterance_fragment(
                        CHANNEL_SAY,
                        "hello collection",
                        Some(std::fs::read(&wav)?),
                        now_tai()?,
                    )?,
                    "voice spoke",
                )
            })
            .unwrap();

        storage
            .with_session(true, |session| {
                assert_eq!(
                    load_route(&session.reader, &session.facts, CHANNEL_SAY)?,
                    route
                );
                let (text, audio) = find!(
                    (text: voice_model::TextHandle, audio: voice_model::AudioHandle),
                    pattern!(&session.facts, [{
                        metadata::tag: KIND_LIVE_RECORD,
                        metadata::tag: KIND_UTTERANCE,
                        utterance::text: ?text,
                        utterance::audio: ?audio,
                    }])
                )
                .next()
                .expect("one live utterance");
                let text: anybytes::View<str> = session.reader.get(text)?;
                let audio: anybytes::Bytes = session.reader.get(audio)?;
                assert_eq!(text.as_ref(), "hello collection");
                assert_eq!(audio.as_ref(), b"synthetic wav bytes");
                Ok(())
            })
            .unwrap();

        let signer = crate::storage::load_signer(&pile, Some(&key)).unwrap();
        let mut pile_storage = open_pile_strict_as(&pile, signer.verifying_key()).unwrap();
        let collection = open_configured(
            &mut pile_storage,
            COLLECTION_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let discovery = discover_target(
            &mut pile_storage,
            COLLECTION_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        assert_eq!(discovery.commits().len(), 2);
        assert!(discovery
            .commits()
            .iter()
            .all(|commit| commit.collection() == collection.handle()));
        pile_storage.close().unwrap();
    }

    #[test]
    fn routing_and_recording_are_observed_by_a_preparing_reader() {
        fn resident_facts(capability: &Voice) -> FactArchive {
            capability
                .storage
                .with_pile(|pile, signer| {
                    let source =
                        open_configured(pile, COLLECTION_SCOPE_ID, signer.verifying_key())?;
                    let succinct = pile.attach(source, simple_to_succinct())?;
                    let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
                    let snapshot = pollster::block_on(async {
                        drop(pile.maintain_attached(succinct, signer).await?);
                        pile.maintain_attached(rank9, signer).await
                    })?;
                    let selected = snapshot.attached(rank9)?;
                    Ok(selected.facts()?)
                })
                .unwrap()
        }

        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("voice.pile");
        let key = directory.path().join("voice.key");
        File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let capability = Voice::new(pile, Some(key));
        let devices = vec!["Private test headphones".to_owned()];
        capability.set_route(Channel::Say, &devices).unwrap();
        let routing = resident_facts(&capability);
        assert_eq!(
            voice_model::route_rows(&routing, CHANNEL_SAY)
                .into_iter()
                .map(|row| row.device)
                .collect::<Vec<_>>(),
            devices
                .iter()
                .map(|device| voice_model::text_handle(device))
                .collect::<Vec<_>>()
        );

        let recorded = capability
            .record(Channel::Say, "A recorded attempt", None, "test attempt")
            .unwrap();
        let recorded_facts = resident_facts(&capability);
        assert!(find!(
            id: Id,
            pattern!(&recorded_facts, [{ ?id @ metadata::tag: KIND_UTTERANCE }])
        )
        .any(|id| id == recorded));
        assert!(
            find!(
                id: Id,
                pattern!(&routing, [{ ?id @ metadata::tag: KIND_UTTERANCE }])
            )
            .next()
            .is_none(),
            "the prior route view remains frozen"
        );
    }

    #[test]
    fn classify_is_fail_closed() {
        assert_eq!(classify("AirPods Max"), DeviceClass::Private);
        assert_eq!(classify("Sony WH-1000XM5"), DeviceClass::Private);
        assert_eq!(classify("Reachy Mini Audio"), DeviceClass::Reachy);
        // Speaker markers beat brand hints: a Beats Pill is a room speaker.
        assert_eq!(classify("Beats Pill"), DeviceClass::Speaker);
        // Anything unrecognised is PUBLIC — never fail-open into Private.
        assert_eq!(classify("Some Unknown Device"), DeviceClass::Speaker);
        assert_eq!(classify("MacBook Pro Speakers"), DeviceClass::Speaker);
    }

    #[test]
    fn say_ladders_all_private_matches_in_priority_order() {
        let devices = [
            dev("MacBook Pro Speakers", true),
            dev("AirPods Max", false),
            dev("AirPods Pro", false),
        ];
        // One pattern can ladder several devices (Max first: enumeration order).
        let l = ladder(route_say(&prefs(&["AirPods"]), &devices));
        assert_eq!(l, vec!["AirPods Max", "AirPods Pro"]);
    }

    #[test]
    fn say_never_ladders_a_speaker_even_when_the_policy_lists_one() {
        let devices = [dev("MacBook Pro Speakers", true), dev("AirPods Max", false)];
        // A (mis)configured policy that puts a speaker FIRST cannot make it play:
        // the ladder holds only the private device.
        let l = ladder(route_say(
            &prefs(&["MacBook Pro Speakers", "AirPods"]),
            &devices,
        ));
        assert_eq!(l, vec!["AirPods Max"]);
    }

    #[test]
    fn say_falls_to_text_when_no_private_device_connected() {
        let devices = [
            dev("MacBook Pro Speakers", true),
            dev("Studio Display Speakers", false),
            dev("Reachy Mini Audio", false),
        ];
        // Even a policy listing ONLY public devices yields TEXT, never sound.
        assert!(matches!(
            route_say(&prefs(&["MacBook", "Studio", "Reachy"]), &devices),
            Routed::Text(_)
        ));
        assert!(matches!(
            route_say(&prefs(&["AirPods"]), &devices),
            Routed::Text(_)
        ));
    }

    #[test]
    fn shout_short_circuits_to_reachy_when_daemon_up() {
        let devices = [
            dev("MacBook Pro Speakers", true),
            dev("Reachy Mini Audio", false),
        ];
        assert!(matches!(
            route_shout(&prefs(&["Reachy", "MacBook"]), &devices, true, None),
            Routed::Reachy
        ));
    }

    #[test]
    fn shout_skips_reachy_when_daemon_down_and_ladders_the_rest() {
        let devices = [
            dev("MacBook Pro Speakers", true),
            dev("Reachy Mini Audio", false),
            dev("Studio Display Speakers", false),
        ];
        let l = ladder(route_shout(
            &prefs(&["Reachy", "Studio", "MacBook"]),
            &devices,
            false,
            None,
        ));
        assert_eq!(l, vec!["Studio Display Speakers", "MacBook Pro Speakers"]);
    }

    #[test]
    fn shout_appends_default_output_as_last_resort() {
        let devices = [
            dev("MacBook Pro Speakers", true),
            dev("Studio Display Speakers", false),
        ];
        // Policy matches nothing: fall to the default output alone.
        let l = ladder(route_shout(&prefs(&["Reachy"]), &devices, false, None));
        assert_eq!(l, vec!["MacBook Pro Speakers"]);
        // Policy matches something: default output still appended as fallback.
        let l = ladder(route_shout(&prefs(&["Studio"]), &devices, false, None));
        assert_eq!(l, vec!["Studio Display Speakers", "MacBook Pro Speakers"]);
    }

    #[test]
    fn shout_local_device_above_reachy_wins() {
        let devices = [
            dev("MacBook Pro Speakers", true),
            dev("Reachy Mini Audio", false),
        ];
        // Reachy below a local match is not a streaming-sink candidate.
        let l = ladder(route_shout(
            &prefs(&["MacBook", "Reachy"]),
            &devices,
            true,
            None,
        ));
        assert_eq!(l, vec!["MacBook Pro Speakers"]);
    }

    #[test]
    fn shout_prefers_reachable_soma_but_say_has_no_soma_path() {
        let devices = [dev("AirPods Max", false), dev("MacBook Pro Speakers", true)];
        assert_eq!(
            route_shout(
                &prefs(&["MacBook"]),
                &devices,
                false,
                Some("http://body:8383"),
            ),
            Routed::Soma("http://body:8383".into()),
        );
        assert!(matches!(
            route_say(&prefs(&["AirPods"]), &devices),
            Routed::Devices(_)
        ));
    }

    // ── adaptive prebuffer math ──

    #[test]
    fn estimate_scales_by_reference_chars_per_second() {
        // Same char count as the reference → the reference's duration;
        // double the chars → double the estimate.
        assert!((estimate_audio_secs(240, 11.46, 240) - 11.46).abs() < 1e-4);
        assert!((estimate_audio_secs(480, 11.46, 240) - 22.92).abs() < 1e-3);
        // Degenerate reference: estimate 0 (the target floor still guards).
        assert_eq!(estimate_audio_secs(100, 11.46, 0), 0.0);
    }

    #[test]
    fn prebuffer_is_margin_only_when_synthesis_keeps_up() {
        // At or above realtime there is no deficit — just the 0.5 s margin,
        // met by the first ~0.64 s chunk: playback starts almost immediately
        // regardless of how long the utterance is.
        assert_eq!(prebuffer_target_secs(10.0, 1.0), 0.5);
        assert_eq!(prebuffer_target_secs(10.0, 1.05), 0.5);
        assert_eq!(prebuffer_target_secs(60.0, 2.0), 0.5);
    }

    #[test]
    fn prebuffer_covers_the_deficit_when_synthesis_is_slow() {
        // 1.4x-slower synthesis (rate ≈ 0.714): buffer ~29% of the utterance.
        let t = prebuffer_target_secs(10.0, 1.0 / 1.4);
        assert!((t - (10.0 * (1.0 - 1.0 / 1.4) + 0.5)).abs() < 1e-4);
        // 2.1x-slower (the live stutter case, rate ≈ 0.476): ~half + margin.
        let t = prebuffer_target_secs(10.0, 1.0 / 2.1);
        assert!(t > 5.7 && t < 5.8, "got {t}");
    }

    #[test]
    fn prebuffer_never_underruns_at_constant_rate() {
        // Simulate: start playback once `prebuffer_target_secs` is met and
        // check production stays ahead of the playhead to the end, over a
        // grid of rates and utterance lengths (buffered capped at the whole
        // utterance — a deficit larger than the text means play-after-drain,
        // which trivially can't underrun).
        for rate in [0.3f32, 1.0 / 2.1, 1.0 / 1.4, 0.9, 1.0, 1.5] {
            for total in [1.0f32, 5.0, 12.0, 60.0] {
                let b = prebuffer_target_secs(total, rate).min(total);
                let mut t = 0.0f32;
                while t <= total {
                    let produced = (b + rate * t).min(total);
                    let played = t.min(total);
                    assert!(
                        produced + 1e-3 >= played,
                        "underrun: rate {rate}, total {total}, t {t}: \
                         produced {produced} < played {played}"
                    );
                    t += 0.05;
                }
            }
        }
    }

    #[test]
    fn describe_names_the_ladder() {
        let routed = Routed::Devices(vec!["AirPods Max".into(), "AirPods Pro".into()]);
        assert_eq!(
            routed.describe(),
            "AirPods Max (native sink; fallbacks: AirPods Pro)"
        );
    }

    #[test]
    fn describe_names_soma_as_the_remote_drained_speaker() {
        assert_eq!(
            Routed::Soma("http://body:8383".into()).describe(),
            "Soma speaker (http://body:8383)"
        );
    }
}

#[cfg(test)]
mod residual_tests {
    use super::*;
    use crate::storage::residual_fixture::{
        is_fault, malformed_in, refuses_incomplete, storage, strand_in, unrelated_fragment,
    };

    /// A foundation of the Voice collection is stranded on another host: a
    /// route set and an utterance are still written, the policy display
    /// answers over what is here and names it, and the policy speech is
    /// played through refuses the incomplete read.
    #[test]
    fn routes_are_set_and_shown_while_a_voice_foundation_is_away() {
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let voice = Voice::with_storage(storage.clone());
        let away = strand_in(&storage, COLLECTION_SCOPE_ID, unrelated_fragment());

        let devices = vec!["AirPods Max".to_owned()];
        voice.set_route(Channel::Say, &devices).unwrap();
        voice
            .record(Channel::Say, "hello", None, "voice: test utterance")
            .unwrap();
        let routes = voice.routes().unwrap();
        assert!(
            routes.notes.iter().any(|note| note.contains(&away)),
            "{:?}",
            routes.notes
        );
        let say = routes
            .iter()
            .find(|policy| policy.channel == Channel::Say)
            .unwrap();
        assert_eq!(say.devices, devices);
        let error = voice.route(Channel::Say).unwrap_err();
        assert!(refuses_incomplete(&error, &away), "{error:#}");
        storage.close().unwrap();
    }

    #[test]
    fn a_malformed_voice_foundation_fails_loudly() {
        let directory = tempfile::tempdir().unwrap();
        let storage = storage(directory.path());
        let voice = Voice::with_storage(storage.clone());
        let pending = malformed_in(&storage, COLLECTION_SCOPE_ID);
        let noted = voice.routes().unwrap();
        assert!(
            noted.notes.iter().any(|note| note.contains(&pending)),
            "{:?}",
            noted.notes
        );
        let error = voice.route(Channel::Say).unwrap_err();
        assert!(refuses_incomplete(&error, &pending), "{error:#}");
        crate::storage::residual_fixture::malformed_attachment_in(&storage, COLLECTION_SCOPE_ID);
        let error = voice.routes().unwrap_err();
        assert!(is_fault(&error), "{error:#}");
        storage.close().unwrap();
    }

    #[test]
    fn typed_voice_routes_and_utterances_sign_with_active_key_and_reopen() -> Result<()> {
        use crate::schemas::voice::KIND_UTTERANCE;
        use crate::storage::{Author, Storage};
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("voice.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let base = Storage::new(path.clone(), Some(key.clone()));
        let root = base.with_authored(|writer, _| {
            let crate::storage::NodeKey::Keyed(node) = writer.key() else {
                unreachable!();
            };
            Ok(Storage::register_keyed_private(
                writer.store(),
                COLLECTION_SCOPE_ID,
                node.public_key(),
            )?
            .handle())
        })?;
        let selected = base.with_collections([(COLLECTION_SCOPE_ID, root)].into());
        let voice = Voice::with_storage(selected.clone());
        let devices = vec!["AirPods Max".to_owned()];
        voice.set_route(Channel::Say, &devices)?;
        let utterance = voice.record(Channel::Say, "sage", None, "voice: typed test")?;

        let reopened = Storage::new(path.clone(), Some(key))
            .with_collections([(COLLECTION_SCOPE_ID, root)].into());
        let reopened_voice = Voice::with_storage(reopened.clone());
        assert_eq!(reopened_voice.route(Channel::Say)?, devices);
        let noted = reopened_voice.routes()?;
        assert!(noted.notes.is_empty(), "{:?}", noted.notes);
        assert_eq!(
            noted
                .iter()
                .find(|policy| policy.channel == Channel::Say)
                .unwrap()
                .devices,
            devices
        );
        reopened.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = reopened.open_collection_read_as(
                writer.store(),
                COLLECTION_SCOPE_ID,
                &node,
                runtime,
            )?;
            let (_, rank9) = crate::storage::attach_fact_indexes(writer.store(), source)?;
            let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            let facts = crate::storage::acquire_facts(&reader, rank9)?;
            assert!(exists!(
                pattern!(&facts, [{ utterance @ metadata::tag: KIND_UTTERANCE }])
            ));
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 2);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })?;

        let other_dir = tempfile::tempdir()?;
        let other_key = other_dir.path().join("other.key");
        signing_key_file::init_typed(&other_key, SCHEME_ML_DSA_44)?;
        let outsider = Voice::with_storage(
            Storage::new(path, Some(other_key))
                .with_collections([(COLLECTION_SCOPE_ID, root)].into()),
        );
        assert!(outsider.route(Channel::Say).is_err());
        assert!(outsider
            .record(Channel::Say, "denied", None, "voice: denied")
            .is_err());
        reopened.with_authored(|writer, _| {
            assert_eq!(writer.store().snapshot()?.keyed_commits(root)?.len(), 2);
            Ok(())
        })?;

        // Absent and malformed unattached keyed foundations: tolerant `routes()`
        // reports both in notes without upkeep failing first; strict `route()`
        // refuses with IncompleteAttachedRead.
        let (absent_hex, malformed_hex) = reopened.with_authored(|writer, _| {
            use crate::storage::NodeKey;
            use triblespace::core::blob::Blob;
            use triblespace::core::collection::{
                empty_metadata_handle, CollectionData, KeyedCommit,
            };
            use triblespace::core::repo::KeyedCommitStore;
            use triblespace::core::signing::{SigningPublicKey, SigningSignature};
            use triblespace::prelude::blobencodings::RawBytes;
            let NodeKey::Keyed(node) = writer.key() else {
                unreachable!();
            };
            let signer = node.signer();
            let absent: CollectionData = Inline::new([0x5a; 32]);
            let malformed_blob = writer
                .store()
                .put::<RawBytes, _>(Blob::<RawBytes>::new(anybytes::Bytes::from_source(
                    b"not a valid simple archive".to_vec(),
                )))
                .map_err(|e| anyhow::anyhow!("put malformed blob: {e:?}"))?;
            let malformed: CollectionData = Inline::new(malformed_blob.raw);
            for data in [absent, malformed] {
                let (record, pub_blob, sig_blob) =
                    KeyedCommit::sign(signer, root, data, empty_metadata_handle())?;
                writer
                    .store()
                    .put::<SigningPublicKey, _>(pub_blob)
                    .map_err(|e| anyhow::anyhow!("put pubkey: {e:?}"))?;
                writer
                    .store()
                    .put::<SigningSignature, _>(sig_blob)
                    .map_err(|e| anyhow::anyhow!("put sig: {e:?}"))?;
                writer
                    .store()
                    .insert_keyed_commit(&record)
                    .map_err(|e| anyhow::anyhow!("insert keyed commit: {e:?}"))?;
            }
            Ok((hex::encode(absent.raw), hex::encode(malformed.raw)))
        })?;
        let noted = reopened_voice.routes()?;
        assert_eq!(
            noted
                .iter()
                .find(|policy| policy.channel == Channel::Say)
                .unwrap()
                .devices,
            devices
        );
        assert!(
            noted.notes.iter().any(|note| note.contains(&absent_hex)),
            "{:?}",
            noted.notes
        );
        assert!(
            noted.notes.iter().any(|note| note.contains(&malformed_hex)),
            "{:?}",
            noted.notes
        );
        let strict_err = reopened_voice.route(Channel::Say).unwrap_err();
        assert!(
            strict_err
                .chain()
                .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()),
            "{strict_err:#}"
        );
        Ok(())
    }

    fn synthetic_vp03(dim: usize, dir: &[f32]) -> Vec<u8> {
        assert_eq!(dir.len(), dim);
        let mut out = Vec::with_capacity(8 + dim * 16);
        out.extend_from_slice(b"VP03");
        out.extend_from_slice(&(dim as u32).to_le_bytes());
        // mu_utt (2 * dim)
        for &v in dir {
            out.extend_from_slice(&v.to_le_bytes());
        }
        for _ in 0..dim {
            out.extend_from_slice(&0.0_f32.to_le_bytes());
        }
        // frame_bg_mean (dim)
        for _ in 0..dim {
            out.extend_from_slice(&0.0_f32.to_le_bytes());
        }
        // frame_dir (dim)
        for &v in dir {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    #[test]
    fn cp01_validation_and_independent_vp03_enrollment() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let pile = dir.path().join("cp.pile");
        let key = dir.path().join("cp.key");
        std::fs::File::create(&pile)?;
        crate::storage::initialize_signer(&pile, Some(&key))?;
        let voice = Voice::new(pile, Some(key));
        let person = Id::new([7; 16]).unwrap();
        let mut cp = vec![0; 768];
        let enroll = |data| voice.enroll_voiceprint(person, data, 0.6, VOICEPRINT_FORMAT_CP01);
        assert!(enroll(vec![0; 767]).is_err());
        for x in [0.0, 2.0, f32::NAN, f32::INFINITY] {
            cp[..4].copy_from_slice(&x.to_le_bytes());
            assert!(enroll(cp.clone()).is_err());
        }
        cp[..4].copy_from_slice(&1f32.to_le_bytes());
        let vp = || {
            voice.enroll_voiceprint(
                person,
                synthetic_vp03(2, &[1., 0.]),
                0.1,
                voice_model::VOICEPRINT_FORMAT_VP03,
            )
        };
        vp()?;
        enroll(cp.clone())?;
        assert_eq!(voice.voiceprints()?.value.len(), 2);
        let vp_id = vp()?;
        let cp_id = enroll(cp)?;
        let rows = voice.voiceprints()?.value;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.id == vp_id));
        assert!(rows.iter().any(|r| r.id == cp_id));
        voice.retire_voiceprint(person)?;
        assert!(voice.voiceprints()?.value.is_empty());
        Ok(())
    }

    #[test]
    fn voiceprint_enroll_supersede_retire_and_validate_vp03() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let pile = directory.path().join("voiceprint.pile");
        let key = directory.path().join("voiceprint.key");
        std::fs::File::create(&pile)?;
        crate::storage::initialize_signer(&pile, Some(&key))?;
        let voice = Voice::new(pile, Some(key));

        let jp = Id::new([0x11; 16]).unwrap();
        let fabio = Id::new([0x22; 16]).unwrap();

        // Reject malformed VP03 payloads and non-finite scores at the boundary.
        assert!(voice
            .enroll_voiceprint(
                jp,
                b"BAD!".to_vec(),
                0.15,
                voice_model::VOICEPRINT_FORMAT_VP03
            )
            .is_err());
        assert!(voice
            .enroll_voiceprint(
                jp,
                synthetic_vp03(4, &[1.0, 0.0, 0.0, 0.0]),
                f64::NAN,
                voice_model::VOICEPRINT_FORMAT_VP03,
            )
            .is_err());
        let mut nan_vp = synthetic_vp03(4, &[1.0, 0.0, 0.0, 0.0]);
        nan_vp[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(voice
            .enroll_voiceprint(jp, nan_vp, 0.15, voice_model::VOICEPRINT_FORMAT_VP03)
            .is_err());

        // Enroll JP, then supersede JP with an updated voiceprint, then enroll Fabio.
        let jp_v1 = synthetic_vp03(4, &[1.0, 0.0, 0.0, 0.0]);
        let jp_id1 = voice.enroll_voiceprint(
            jp,
            jp_v1.clone(),
            0.14,
            voice_model::VOICEPRINT_FORMAT_VP03,
        )?;
        let list1 = voice.voiceprints()?;
        assert_eq!(list1.len(), 1);
        assert_eq!(list1[0].id, jp_id1);
        assert_eq!(list1[0].person, jp);
        assert_eq!(list1[0].min_score, 0.14);
        assert_eq!(list1[0].data, jp_v1);

        let jp_v2 = synthetic_vp03(4, &[0.9, 0.1, 0.0, 0.0]);
        let jp_id2 = voice.enroll_voiceprint(
            jp,
            jp_v2.clone(),
            0.16,
            voice_model::VOICEPRINT_FORMAT_VP03,
        )?;
        assert_ne!(jp_id1, jp_id2);
        let fabio_v1 = synthetic_vp03(4, &[0.0, 1.0, 0.0, 0.0]);
        let fabio_id = voice.enroll_voiceprint(
            fabio,
            fabio_v1.clone(),
            0.15,
            voice_model::VOICEPRINT_FORMAT_VP03,
        )?;

        let list2 = voice.voiceprints()?;
        assert_eq!(list2.len(), 2);
        assert_eq!(list2[0].id, jp_id2);
        assert_eq!(list2[0].min_score, 0.16);
        assert_eq!(list2[1].id, fabio_id);
        assert_eq!(list2[1].person, fabio);

        // Retiring JP removes JP monotonically while Fabio stays enrolled.
        assert!(voice.retire_voiceprint(jp)?.is_some());
        assert!(voice.retire_voiceprint(jp)?.is_none());
        let list3 = voice.voiceprints()?;
        assert_eq!(list3.len(), 1);
        assert_eq!(list3[0].person, fabio);
        assert_eq!(list3[0].data, fabio_v1);
        Ok(())
    }

    #[cfg(feature = "discord-hearing")]
    #[test]
    fn loaded_speaker_bank_identifies_abstains_and_handles_concurrent_heads() -> Result<()> {
        use crate::discord::{SpeakerAttribution, UnknownSpeakerReason};
        use crate::relations::{ProfileInput, Relations};
        use mary::hear::ProsodyFrames;
        use mary::models::voxtral::voiceprint::AttributionConfig;

        let directory = tempfile::tempdir()?;
        let pile = directory.path().join("bank.pile");
        let key = directory.path().join("bank.key");
        std::fs::File::create(&pile)?;
        crate::storage::initialize_signer(&pile, Some(&key))?;
        let storage = crate::storage::Storage::new(pile, Some(key));

        let relations = Relations::with_storage(storage.clone());
        let jp = relations
            .add(
                ProfileInput {
                    label: "JP".to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )?
            .person;
        let fabio = relations
            .add(
                ProfileInput {
                    label: "Fabio".to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )?
            .person;

        let voice = Voice::with_storage(storage.clone());
        // Single-speaker bank: identified margin must be None (never inf).
        voice.enroll_voiceprint(
            jp,
            synthetic_vp03(4, &[1.0, 0.0, 0.0, 0.0]),
            0.50,
            voice_model::VOICEPRINT_FORMAT_VP03,
        )?;
        let bank_one = voice.load_speaker_bank()?.value;
        assert_eq!(bank_one.len(), 1);
        let jp_frames = ProsodyFrames {
            frames: vec![1.0, 0.0, 0.0, 0.0],
            count: 1,
            dim: 4,
        };
        let one_decision =
            bank_one.attribute_frames(&jp_frames, None, AttributionConfig::default())?;
        assert!(matches!(
            one_decision,
            SpeakerAttribution::Identified {
                person,
                ref label,
                score,
                margin: None,
            } if person == jp && label == "JP" && (score - 1.0).abs() < 1e-5
        ));

        // Two-speaker bank: JP vs Fabio vs unknown stranger vs 50/50 ambiguous overlap vs NaN.
        voice.enroll_voiceprint(
            fabio,
            synthetic_vp03(4, &[0.0, 1.0, 0.0, 0.0]),
            0.50,
            voice_model::VOICEPRINT_FORMAT_VP03,
        )?;
        let bank = voice.load_speaker_bank()?.value;
        assert_eq!(bank.len(), 2);

        assert!(matches!(
            bank.attribute_frames(&jp_frames, None, AttributionConfig::default())?,
            SpeakerAttribution::Identified {
                person,
                ref label,
                margin: Some(m),
                ..
            } if person == jp && label == "JP" && m > 0.9
        ));
        let fabio_frames = ProsodyFrames {
            frames: vec![0.0, 1.0, 0.0, 0.0],
            count: 1,
            dim: 4,
        };
        assert!(matches!(
            bank.attribute_frames(&fabio_frames, None, AttributionConfig::default())?,
            SpeakerAttribution::Identified {
                person,
                ref label,
                margin: Some(m),
                ..
            } if person == fabio && label == "Fabio" && m > 0.9
        ));
        let stranger = ProsodyFrames {
            frames: vec![0.0, 0.0, 1.0, 0.0],
            count: 1,
            dim: 4,
        };
        assert!(matches!(
            bank.attribute_frames(&stranger, None, AttributionConfig::default())?,
            SpeakerAttribution::Unknown {
                reason: UnknownSpeakerReason::BelowThreshold,
                ..
            }
        ));
        let overlap = ProsodyFrames {
            frames: vec![0.7071, 0.7071, 0.0, 0.0],
            count: 1,
            dim: 4,
        };
        assert!(matches!(
            bank.attribute_frames(&overlap, None, AttributionConfig::default())?,
            SpeakerAttribution::Unknown {
                reason: UnknownSpeakerReason::AmbiguousMargin,
                ..
            }
        ));
        let nan_frames = ProsodyFrames {
            frames: vec![f32::NAN, 0.0, 0.0, 0.0],
            count: 1,
            dim: 4,
        };
        assert!(
            bank.attribute_frames(&nan_frames, None, AttributionConfig::default())
                .is_err(),
            "non-finite frames must fail closed rather than identify a speaker"
        );

        // Open-world concurrent enrollment: a second unsuperseded JP head must NOT
        // make JP cancel himself out as AmbiguousMargin.
        let concurrent_jp = voice_model::voiceprint_fragment(
            jp,
            synthetic_vp03(4, &[0.98, 0.0, 0.199, 0.0]),
            0.50,
            voice_model::VOICEPRINT_FORMAT_VP03,
            &[],
            now_tai()?,
        )?;
        VoiceStorage { storage: &storage }.with_session(false, |session| {
            session.commit(concurrent_jp, "concurrent jp voiceprint")?;
            Ok(())
        })?;
        let bank_conflict = voice.load_speaker_bank()?.value;
        assert_eq!(bank_conflict.len(), 2);
        assert!(matches!(
            bank_conflict.attribute_frames(&jp_frames, None, AttributionConfig::default())?,
            SpeakerAttribution::Identified {
                person,
                ref label,
                margin: Some(m),
                ..
            } if person == jp && label == "JP" && m > 0.9
        ));
        Ok(())
    }
}

#[cfg(all(test, feature = "discord-hearing"))]
mod voiceprint_enrollment_tests {
    use super::*;

    fn make_tone(freq_hz: f32, rate: usize, len_samples: usize) -> Vec<f32> {
        (0..len_samples)
            .map(|i| {
                let t = i as f32 / rate as f32;
                0.25 * (2.0 * std::f32::consts::PI * freq_hz * t).sin()
            })
            .collect()
    }

    fn make_wav_pcm16(samples: &[f32], rate: u32) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + samples.len() * 2);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            wav.extend_from_slice(&v.to_le_bytes());
        }
        wav
    }

    /// Deterministic encoder stub mapping frequency content into orthogonal 8-d features
    /// so we can test living-room RIR augmentation + shrinkage-LDA + SpeakerBank end-to-end on CPU.
    fn stub_extract_frames(pcm: &[f32]) -> Result<(Vec<f32>, usize, usize)> {
        let dim = 8usize;
        let n_frames = (pcm.len() / VOICEPRINT_SAMPLES_PER_FRAME).max(1);
        let mut frames = Vec::with_capacity(n_frames * dim);
        for t in 0..n_frames {
            let s0 = (t * VOICEPRINT_SAMPLES_PER_FRAME).min(pcm.len());
            let s1 = ((t + 1) * VOICEPRINT_SAMPLES_PER_FRAME).min(pcm.len());
            let slice = &pcm[s0..s1];
            // Zero-crossing rate separates low-freq target (~220 Hz) from high-freq bg (~900 Hz).
            let mut zc = 0usize;
            for w in slice.windows(2) {
                if (w[0] >= 0.0) != (w[1] >= 0.0) {
                    zc += 1;
                }
            }
            let zcr = zc as f32 / slice.len().max(1) as f32;
            let mut feat = [0.0f32; 8];
            if zcr < 0.06 {
                feat[0] = 1.0;
                feat[1] = 0.25;
            } else {
                feat[2] = 1.0;
                feat[3] = 0.25;
            }
            frames.extend_from_slice(&feat);
        }
        Ok((frames, n_frames, dim))
    }

    #[test]
    fn enroll_voiceprint_from_clips_augments_fits_and_loads_into_speaker_bank() {
        use mary::hear::ProsodyFrames;
        use mary::models::voxtral::voiceprint::AttributionConfig;

        // 1. WAV decoding & resampling (16 kHz identity + 48 kHz -> 16 kHz).
        let raw_16k = make_tone(220.0, 16_000, 16_000);
        let decoded_16k = decode_wav_16k_mono(&make_wav_pcm16(&raw_16k, 16_000)).unwrap();
        assert_eq!(decoded_16k.len(), 16_000);
        let raw_48k = make_tone(220.0, 48_000, 48_000);
        let decoded_48k = decode_wav_16k_mono(&make_wav_pcm16(&raw_48k, 48_000)).unwrap();
        assert!(
            (decoded_48k.len() as isize - 16_000).abs() <= 64,
            "48 kHz 1s clip should resample near 16,000 samples, got {}",
            decoded_48k.len()
        );

        // 2. Living-room RIR + 2-voice overlap augmentation + shrinkage-LDA enrollment into Voice.
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("voice.pile");
        let key = dir.path().join("voice.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let storage = crate::storage::Storage::new(pile, Some(key));
        let voice = Voice::with_storage(storage.clone());
        let person = crate::relations::Relations::with_storage(storage.clone())
            .add(
                crate::relations::ProfileInput {
                    label: "JP".to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap()
            .person;

        let pos = vec![
            make_tone(200.0, 16_000, 16_000),
            make_tone(230.0, 16_000, 16_000),
        ];
        let bg_speech = vec![
            make_tone(900.0, 16_000, 16_000),
            make_tone(1100.0, 16_000, 16_000),
        ];
        let bg_nonspeech = vec![make_tone(1600.0, 16_000, 16_000)];

        let summary = voice
            .enroll_voiceprint_from_clips(
                person,
                &pos,
                &bg_speech,
                &bg_nonspeech,
                true,
                0.20,
                stub_extract_frames,
            )
            .unwrap();
        assert!(summary.stats.living_room_augmented);
        assert!(summary.stats.discriminative);
        assert_eq!(summary.stats.dim, 8);
        assert!(summary.stats.augmented_positive_clips > pos.len());
        assert!(summary.stats.augmented_background_clips > bg_speech.len());

        // 3. Reload through Voice::load_speaker_bank and attribute target vs orthogonal unknown.
        let bank = voice.load_speaker_bank().unwrap().value;
        let target_frames = ProsodyFrames {
            frames: vec![1.0, 0.25, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0].repeat(6),
            count: 6,
            dim: 8,
        };
        let hit = bank
            .attribute_frames(&target_frames, None, AttributionConfig::default())
            .unwrap();
        assert!(
            matches!(
                hit,
                crate::discord::SpeakerAttribution::Identified { person: p, ref label, .. }
                if p == person && label == "JP"
            ),
            "expected Identified JP, got {hit:?}"
        );
        let unknown_frames = ProsodyFrames {
            frames: vec![0.0, 0.0, 1.0, 0.25, 0.0, 0.0, 0.0, 0.0].repeat(6),
            count: 6,
            dim: 8,
        };
        let miss = bank
            .attribute_frames(&unknown_frames, None, AttributionConfig::default())
            .unwrap();
        assert!(
            matches!(miss, crate::discord::SpeakerAttribution::Unknown { .. }),
            "expected Unknown on orthogonal background speaker, got {miss:?}"
        );
        storage.close().unwrap();
    }

    #[cfg(feature = "discord-hearing")]
    #[test]
    fn enroll_calibrated_voiceprint_enrolls_separated_and_refuses_overlap() {
        use mary::models::voxtral::voiceprint::{AttributionConfig, DEFAULT_CALIB_POS_QUANTILE};
        use triblespace::core::id::genid;

        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("cal-voiceprint.pile");
        let key = dir.path().join("cal-voiceprint.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let storage = crate::storage::Storage::new(pile, Some(key));
        let voice = Voice::with_storage(storage);

        let sine = |freq: f32, len: usize| -> Vec<f32> {
            (0..len)
                .map(|i| 0.25 * (2.0 * std::f32::consts::PI * freq * (i as f32) / 16_000.0).sin())
                .collect()
        };
        let train_pos = vec![sine(220.0, 2_560), sine(230.0, 2_560)];
        let train_bg = vec![sine(660.0, 2_560), sine(710.0, 2_560)];
        let calib_pos = vec![sine(225.0, 2_560), sine(235.0, 2_560)];
        let calib_neg = vec![sine(680.0, 2_560), sine(740.0, 2_560)];

        // Deterministic spectral-band feature extractor (dim = 4, 2 frames per clip).
        let extract = |pcm: &[f32]| -> Result<(Vec<f32>, usize, usize)> {
            let energy_at = |freq: f32| -> f32 {
                let (mut re, mut im) = (0.0f32, 0.0f32);
                for (i, &x) in pcm.iter().enumerate() {
                    let ph = 2.0 * std::f32::consts::PI * freq * (i as f32) / 16_000.0;
                    re += x * ph.cos();
                    im += x * ph.sin();
                }
                (re * re + im * im).sqrt() / (pcm.len().max(1) as f32)
            };
            let f = [energy_at(225.0), energy_at(690.0), 0.05, 0.02];
            Ok((vec![f[0], f[1], f[2], f[3], f[0], f[1], f[2], f[3]], 2, 4))
        };

        let person = *genid();
        // 1. Overlapping calibration clips (swapped) must fail loudly with zero commits.
        let err = voice
            .enroll_calibrated_voiceprint_from_clips(
                person,
                &train_pos,
                &train_bg,
                &[],
                &calib_neg,
                &calib_pos,
                false,
                DEFAULT_CALIB_POS_QUANTILE,
                extract,
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("not separated"),
            "unexpected err: {err:#}"
        );
        assert!(voice.voiceprints().unwrap().value.is_empty());

        // 2. Cleanly separated calibration clips enroll with auto-calibrated min_score.
        let enrolled = voice
            .enroll_calibrated_voiceprint_from_clips(
                person,
                &train_pos,
                &train_bg,
                &[],
                &calib_pos,
                &calib_neg,
                false,
                DEFAULT_CALIB_POS_QUANTILE,
                extract,
            )
            .unwrap();
        assert!(enrolled.calibration.separated);
        assert_eq!(enrolled.summary.person, person);
        assert!(
            enrolled.summary.min_score > f64::from(enrolled.calibration.neg_max)
                && enrolled.summary.min_score < f64::from(enrolled.calibration.pos_quantile_score)
        );

        let bank = voice.load_speaker_bank().unwrap().value;
        assert_eq!(bank.len(), 1);
        let (pf_pos, c_pos, d_pos) = extract(&sine(228.0, 2_560)).unwrap();
        let dec_pos = bank
            .attribute_frames(
                &mary::hear::ProsodyFrames {
                    frames: pf_pos,
                    count: c_pos,
                    dim: d_pos,
                },
                None,
                AttributionConfig::default(),
            )
            .unwrap();
        assert!(matches!(
            dec_pos,
            crate::discord::SpeakerAttribution::Identified { person: p, .. } if p == person
        ));
        let (pf_neg, c_neg, d_neg) = extract(&sine(700.0, 2_560)).unwrap();
        let dec_neg = bank
            .attribute_frames(
                &mary::hear::ProsodyFrames {
                    frames: pf_neg,
                    count: c_neg,
                    dim: d_neg,
                },
                None,
                AttributionConfig::default(),
            )
            .unwrap();
        assert!(matches!(
            dec_neg,
            crate::discord::SpeakerAttribution::Unknown { .. }
        ));
    }
}
