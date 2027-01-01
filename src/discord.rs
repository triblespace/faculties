//! Shared Discord collection semantics.
//!
//! The core functions below are the single read model used by the CLI, MCP,
//! and GORBIE widget. They know nothing about HTTP or mutable cursors:
//! selects immutable semantic message versions, presents independently
//! observed user profiles, and computes the connected coverage frontier from
//! explicit numeric intervals.
//!
//! `discord live` ([`live`]) is the faculty's resident process: it holds
//! Discord's one gateway session ([`gateway`]), stores the messages it reads
//! in the collection ([`intake`]), and, with the `discord-voice` feature,
//! joins a voice channel through the same session to play the say requests
//! `discord say` publishes into the collection ([`say`],
//! [`say_request_fragment`]); with the `discord-hearing` feature it also
//! hears everybody else there ([`hearing`]), and stores what each says, transcript and audio, as
//! messages in the voice channel ([`utterance_fragment`]). Who comes into
//! and leaves the voice channel ([`presence`]) is stored there too, as
//! system notices ([`presence_fragment`]).

pub mod cli;
pub mod gateway;
#[cfg(feature = "discord-hearing")]
pub mod hearing;
pub mod index;
pub mod intake;
pub mod live;
pub mod mcp;
pub mod operations;
pub mod presence;
pub mod render;
pub mod room;
pub mod say;
#[cfg(feature = "discord-voice")]
pub mod voice;
#[cfg(feature = "discord-hearing")]
pub mod voice_message;

pub use operations::{
    message_body, AllowedMentions, Channel, ChannelListing, ChannelPull, ChannelReceipt, Discord,
    GuildChannels, History, Https, ObservedMessage, PageRequest, PresenceChange, PullOptions,
    PullReport, ReadOptions, ReplyQuote, ReplyRelation, ReplyTarget, Rest, SendAttachment,
    SendReceipt, SendTransport, Sentence, Source, UnreadableReply, Utterance,
};

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{bail, Context, Result};
use hifitime::Epoch;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval, U256BE};
use triblespace::prelude::*;

use crate::schemas::archive::archive;
use crate::schemas::discord::discord;

pub type TextHandle = Inline<Handle<UTF8String>>;

/// Why open-set speaker attribution abstained instead of naming an enrolled person.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum UnknownSpeakerReason {
    EmptyBank,
    BelowThreshold,
    AmbiguousMargin,
    Conflicting,
}

impl UnknownSpeakerReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EmptyBank => "empty_bank",
            Self::BelowThreshold => "below_threshold",
            Self::AmbiguousMargin => "ambiguous_margin",
            Self::Conflicting => "conflicting",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "empty_bank" => Some(Self::EmptyBank),
            "below_threshold" => Some(Self::BelowThreshold),
            "ambiguous_margin" => Some(Self::AmbiguousMargin),
            "conflicting" => Some(Self::Conflicting),
            _ => None,
        }
    }
}

/// Open-set voice speaker attribution recorded on a heard utterance or sentence
/// (`Goal c609e223`, Astra `872a8919`).
///
/// Explicit abstention (`Unknown`) is first-class so an unknown, unconfident,
/// or conflicting voice is never mistaken for an enrolled person.
#[derive(Clone, Debug, PartialEq)]
pub enum SpeakerAttribution {
    Identified {
        person: Id,
        label: String,
        score: f64,
        margin: Option<f64>,
    },
    Unknown {
        reason: UnknownSpeakerReason,
        best_score: Option<f64>,
        margin: Option<f64>,
    },
}

impl SpeakerAttribution {
    /// Validate that every recorded numeric field is finite and labels are non-empty.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Identified {
                label,
                score,
                margin,
                ..
            } => {
                anyhow::ensure!(
                    !label.trim().is_empty(),
                    "identified speaker label must not be empty"
                );
                anyhow::ensure!(score.is_finite(), "identified speaker score must be finite");
                if let Some(m) = margin {
                    anyhow::ensure!(m.is_finite(), "identified speaker margin must be finite");
                }
            }
            Self::Unknown {
                best_score, margin, ..
            } => {
                if let Some(s) = best_score {
                    anyhow::ensure!(s.is_finite(), "unknown speaker best_score must be finite");
                }
                if let Some(m) = margin {
                    anyhow::ensure!(m.is_finite(), "unknown speaker margin must be finite");
                }
            }
        }
        Ok(())
    }

    /// Render the shared speaker attribution badge for `discord read` and `orient`.
    pub fn format_badge(&self) -> String {
        match self {
            Self::Identified {
                label,
                score,
                margin,
                ..
            } => match margin.filter(|m| m.is_finite()) {
                Some(m) => format!("[speaker: {label}, score {score:.2}, margin {m:.2}]"),
                None => format!("[speaker: {label}, score {score:.2}]"),
            },
            Self::Unknown {
                reason,
                best_score,
                margin,
            } => {
                let mut parts = vec![format!("unknown ({})", reason.as_str())];
                if let Some(s) = best_score.filter(|s| s.is_finite()) {
                    parts.push(format!("score {s:.2}"));
                }
                if let Some(m) = margin.filter(|m| m.is_finite()) {
                    parts.push(format!("margin {m:.2}"));
                }
                format!("[speaker: {}]", parts.join(", "))
            }
        }
    }
}

/// Read open-set speaker attribution attached to one Discord observation
/// (utterance or heard sentence). Fails closed to `Unknown(Conflicting)` if
/// an observation simultaneously asserts conflicting identities or mixes
/// `speaker_person` with `kind_speaker_unknown`.
pub fn read_speaker_attribution<P, R>(
    facts: &P,
    reader: &R,
    observation: Id,
) -> Option<SpeakerAttribution>
where
    P: TriblePattern,
    R: BlobStoreGet,
{
    let persons: BTreeSet<Id> = find!(
        person: Id,
        pattern!(facts, [{ observation @ discord::speaker_person: ?person }])
    )
    .collect();
    let is_unknown = exists!(pattern!(facts, [{
        observation @ metadata::tag: discord::kind_speaker_unknown,
    }]));
    let reason_handles: BTreeSet<TextHandle> = find!(
        reason: TextHandle,
        pattern!(facts, [{ observation @ discord::speaker_unknown_reason: ?reason }])
    )
    .collect();
    if !is_unknown && persons.is_empty() && reason_handles.is_empty() {
        return None;
    }

    let mut scores: Vec<f64> = find!(
        score: f64,
        pattern!(facts, [{ observation @ discord::speaker_score: ?score }])
    )
    .filter(|s| s.is_finite())
    .collect();
    scores.sort_by(f64::total_cmp);
    let score = scores.last().copied();

    let mut margins: Vec<f64> = find!(
        margin: f64,
        pattern!(facts, [{ observation @ discord::speaker_margin: ?margin }])
    )
    .filter(|m| m.is_finite())
    .collect();
    margins.sort_by(f64::total_cmp);
    let margin = margins.last().copied();

    if is_unknown || !reason_handles.is_empty() {
        let reason = if !persons.is_empty() {
            UnknownSpeakerReason::Conflicting
        } else {
            let decoded: BTreeSet<UnknownSpeakerReason> = reason_handles
                .into_iter()
                .filter_map(|handle| {
                    let text: View<str> = reader.get(handle).ok()?;
                    UnknownSpeakerReason::parse(text.as_ref())
                })
                .collect();
            if decoded.len() > 1 {
                UnknownSpeakerReason::Conflicting
            } else {
                decoded
                    .into_iter()
                    .next()
                    .unwrap_or(UnknownSpeakerReason::BelowThreshold)
            }
        };
        return Some(SpeakerAttribution::Unknown {
            reason,
            best_score: score,
            margin,
        });
    }

    if persons.len() > 1 {
        return Some(SpeakerAttribution::Unknown {
            reason: UnknownSpeakerReason::Conflicting,
            best_score: score,
            margin,
        });
    }

    let person = *persons.first().expect("one attributed speaker person");
    let Some(score) = score else {
        // An identification without a finite score fails closed to unknown.
        return Some(SpeakerAttribution::Unknown {
            reason: UnknownSpeakerReason::Conflicting,
            best_score: None,
            margin,
        });
    };
    let labels: BTreeSet<String> = find!(
        handle: TextHandle,
        pattern!(facts, [{ observation @ discord::speaker_label: ?handle }])
    )
    .filter_map(|handle| {
        let text: View<str> = reader.get(handle).ok()?;
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
    .collect();
    let label = if labels.is_empty() {
        format!("{person:x}")[..8].to_owned()
    } else {
        labels.into_iter().collect::<Vec<_>>().join(" / ")
    };
    Some(SpeakerAttribution::Identified {
        person,
        label,
        score,
        margin,
    })
}

struct StampedSpeaker {
    person: Option<Id>,
    label: Option<TextHandle>,
    score: Option<f64>,
    margin: Option<f64>,
    unknown_tag: Option<Id>,
    unknown_reason: Option<TextHandle>,
}

fn stamp_speaker_attribution(
    fragment: &mut Fragment,
    speaker: Option<&SpeakerAttribution>,
) -> Result<StampedSpeaker> {
    let Some(speaker) = speaker else {
        return Ok(StampedSpeaker {
            person: None,
            label: None,
            score: None,
            margin: None,
            unknown_tag: None,
            unknown_reason: None,
        });
    };
    speaker.validate()?;
    Ok(match speaker {
        SpeakerAttribution::Identified {
            person,
            label,
            score,
            margin,
        } => StampedSpeaker {
            person: Some(*person),
            label: Some(fragment.put::<UTF8String, _>(label.trim().to_owned())),
            score: Some(*score),
            margin: *margin,
            unknown_tag: None,
            unknown_reason: None,
        },
        SpeakerAttribution::Unknown {
            reason,
            best_score,
            margin,
        } => StampedSpeaker {
            person: None,
            label: None,
            score: *best_score,
            margin: *margin,
            unknown_tag: Some(discord::kind_speaker_unknown),
            unknown_reason: Some(fragment.put::<UTF8String, _>(reason.as_str().to_owned())),
        },
    })
}

/// Public authentication references, never decrypted credential bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuthStatus {
    pub heads: BTreeSet<Id>,
    pub secret_versions: BTreeSet<Id>,
}

impl AuthStatus {
    /// Authentication requires a settled intention, not an arbitrary winner
    /// among concurrent revisions or alternative references.
    pub fn selected(&self) -> Result<Id> {
        if self.heads.is_empty() {
            bail!("Discord authentication is not configured; bind an exact Secrets version with discord auth set");
        }
        if self.heads.len() != 1 || self.secret_versions.len() != 1 {
            bail!("Discord authentication is unsettled; inspect discord auth status and reconcile with discord auth set");
        }
        Ok(*self.secret_versions.first().expect("one selected version"))
    }
}

pub fn auth_status<P: TriblePattern>(facts: &P) -> AuthStatus {
    let candidates = find!(revision: Id, pattern!(facts, [{
        ?revision @ metadata::tag: discord::kind_auth,
    }]));
    let heads = latest(facts, metadata::supersedes.id(), candidates);
    let secret_versions = heads
        .iter()
        .flat_map(|revision| {
            find!(secret: Id, pattern!(facts, [{
                *revision @ discord::auth_secret_version: ?secret,
            }]))
        })
        .collect();
    AuthStatus {
        heads,
        secret_versions,
    }
}

pub fn auth_fragment(secret: Id, predecessors: impl IntoIterator<Item = Id>) -> Fragment {
    entity! { _ @
        metadata::tag: discord::kind_auth,
        discord::auth_secret_version: secret,
        metadata::supersedes*: predecessors,
    }
}

/// Validate and decode Discord's canonical decimal representation of a
/// snowflake. Zero is not a Discord object id; coverage boundaries may use
/// zero internally and are stored as numeric values instead.
pub fn validate_snowflake(raw: &str) -> Result<u64> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("snowflake must contain only decimal digits");
    }
    let value = raw
        .parse::<u64>()
        .with_context(|| format!("snowflake '{raw}' is outside u64"))?;
    if value == 0 || value.to_string() != raw {
        bail!("snowflake must be a canonical positive u64");
    }
    Ok(value)
}

pub fn message_anchor_fragment(external_id: &str) -> Result<Fragment> {
    validate_snowflake(external_id).context("invalid Discord message id")?;
    Ok(entity! { _ @ discord::message_id: external_id.to_owned() })
}

/// Whether the message Discord names `message_external_id` is stored as a
/// message in the channel Discord names `channel_external_id`: some
/// observation of it there, whatever else it carries. What a send that
/// replies to it asks before posting. Both are asked by their Discord ids,
/// never by an anchor computed from them.
pub fn message_stored_in<P: TriblePattern>(
    facts: &P,
    channel_external_id: &str,
    message_external_id: &str,
) -> bool {
    let channel: TextHandle = channel_external_id.to_owned().to_blob().get_handle();
    let message: TextHandle = message_external_id.to_owned().to_blob().get_handle();
    exists!(pattern!(facts, [
        { _?anchor @ discord::message_id: message },
        {
            _?observation @
            metadata::tag: archive::kind_message,
            discord::message: _?anchor,
            discord::channel: _?channel,
        },
        { _?channel @ discord::channel_id: channel },
    ]))
}

/// Something said in a voice channel, as a message there: the stable anchor
/// of who spoke in which channel from when ([`discord::kind_utterance`],
/// since no snowflake names it), and the observation that links it to the
/// transcript as content and to its audio: a 16 kHz mono 16-bit PCM WAV
/// ([`discord::utterance_audio`]) when `wav` is given, and the stored
/// attachment it was heard from, a voice message's recording, when
/// `attachment` is ([`archive::attachment`], as the message itself links
/// it; no audio is stored again). `start` is when the utterance began, as
/// the point interval a message's `metadata::created_at` is. With the channel
/// and user anchors, so the fragment stands on its own.
pub fn utterance_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
    transcript: &str,
    wav: Option<Vec<u8>>,
    attachment: Option<Id>,
) -> Result<Fragment> {
    utterance_line_fragment(
        channel_external_id,
        user_external_id,
        start,
        transcript,
        wav,
        attachment,
        None,
        None,
    )
}

/// [`utterance_fragment`], published in an exclusive voice notification
/// period: the observation is a [`discord::kind_exclusive_message`] naming
/// `exclusive`'s periods and recipients, never an `archive::kind_message`, so
/// only the recipients are notified and a reader that knows nothing of
/// exclusive periods never presents it.
pub fn exclusive_utterance_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
    transcript: &str,
    wav: Option<Vec<u8>>,
    attachment: Option<Id>,
    exclusive: &ExclusiveRecipients,
) -> Result<Fragment> {
    utterance_line_fragment(
        channel_external_id,
        user_external_id,
        start,
        transcript,
        wav,
        attachment,
        Some(exclusive),
        None,
    )
}

/// A utterance line as `discord live` publishes it: shared (`exclusive`
/// None) or exclusive, with the [`discord::publisher`] that published it
/// when given.
pub fn utterance_line_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
    transcript: &str,
    wav: Option<Vec<u8>>,
    attachment: Option<Id>,
    exclusive: Option<&ExclusiveRecipients>,
    publisher: Option<Id>,
) -> Result<Fragment> {
    utterance_line_fragment_with_speaker(
        channel_external_id,
        user_external_id,
        start,
        transcript,
        wav,
        attachment,
        exclusive,
        publisher,
        None,
    )
}

/// [`utterance_line_fragment`] with optional open-set [`SpeakerAttribution`].
#[allow(clippy::too_many_arguments)]
pub fn utterance_line_fragment_with_speaker(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
    transcript: &str,
    wav: Option<Vec<u8>>,
    attachment: Option<Id>,
    exclusive: Option<&ExclusiveRecipients>,
    publisher: Option<Id>,
    speaker: Option<&SpeakerAttribution>,
) -> Result<Fragment> {
    let (mut fragment, channel, user, utterance) =
        utterance_anchor(channel_external_id, user_external_id, start)?;
    let audio = wav.map(|wav| fragment.put::<RawBytes, _>(wav));
    let stamped = stamp_speaker_attribution(&mut fragment, speaker)?;
    let (tag, periods, recipients) = ExclusiveRecipients::stamp(
        exclusive,
        archive::kind_message,
        discord::kind_exclusive_message,
    );
    let mut tags = BTreeSet::from([tag]);
    if let Some(unknown_tag) = stamped.unknown_tag {
        tags.insert(unknown_tag);
    }
    fragment += entity! { _ @
        metadata::tag*: tags,
        discord::message: utterance,
        discord::channel: channel,
        archive::author: user,
        archive::content: transcript.to_owned(),
        metadata::created_at: start,
        discord::utterance_audio?: audio,
        archive::attachment?: attachment,
        discord::exclusive_period*: periods,
        discord::addressee*: recipients,
        discord::publisher?: publisher,
        discord::speaker_person?: stamped.person,
        discord::speaker_label?: stamped.label,
        discord::speaker_score?: stamped.score,
        discord::speaker_margin?: stamped.margin,
        discord::speaker_unknown_reason?: stamped.unknown_reason,
    };
    Ok(fragment)
}

/// Who a line published in exclusive voice notification periods
/// ([`discord::kind_exclusive_voice_request`]) notifies: the periods that
/// covered it when `discord live` published it, and their recipients, bound
/// onto the line itself so a reader needs nothing else (not even the
/// request) to know whom to notify.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExclusiveRecipients {
    pub periods: BTreeSet<Id>,
    pub recipients: BTreeSet<Id>,
}

impl ExclusiveRecipients {
    /// The tag and the period facts of a line: `plain` with none when it is
    /// shared, `tagged` with the periods and recipients when it is exclusive.
    fn stamp(exclusive: Option<&Self>, plain: Id, tagged: Id) -> (Id, BTreeSet<Id>, BTreeSet<Id>) {
        match exclusive {
            Some(exclusive) => (
                tagged,
                exclusive.periods.clone(),
                exclusive.recipients.clone(),
            ),
            None => (plain, BTreeSet::new(), BTreeSet::new()),
        }
    }
}

/// A sentence somebody finished in a voice channel while they went on
/// speaking ([`discord::kind_heard_sentence`]): linked to the anchor of the
/// utterance that began at `start`, the one [`utterance_fragment`] stores
/// once it closes, and dated `heard` (when the hearing had heard it). No
/// audio and no message: the utterance keeps both. With the channel, user
/// and utterance anchors, so the fragment stands on its own.
pub fn sentence_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
    heard: Inline<NsTAIInterval>,
    sentence: &str,
) -> Result<Fragment> {
    sentence_line_fragment(
        channel_external_id,
        user_external_id,
        start,
        heard,
        sentence,
        None,
        None,
    )
}

/// [`sentence_fragment`], published in an exclusive voice notification
/// period: a [`discord::kind_exclusive_sentence`] naming `exclusive`'s periods
/// and recipients, never a [`discord::kind_heard_sentence`].
pub fn exclusive_sentence_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
    heard: Inline<NsTAIInterval>,
    sentence: &str,
    exclusive: &ExclusiveRecipients,
) -> Result<Fragment> {
    sentence_line_fragment(
        channel_external_id,
        user_external_id,
        start,
        heard,
        sentence,
        Some(exclusive),
        None,
    )
}

/// A sentence line as `discord live` publishes it: shared (`exclusive`
/// None) or exclusive, with the [`discord::publisher`] that published it
/// when given.
pub fn sentence_line_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
    heard: Inline<NsTAIInterval>,
    sentence: &str,
    exclusive: Option<&ExclusiveRecipients>,
    publisher: Option<Id>,
) -> Result<Fragment> {
    sentence_line_fragment_with_speaker(
        channel_external_id,
        user_external_id,
        start,
        heard,
        sentence,
        exclusive,
        publisher,
        None,
    )
}

/// [`sentence_line_fragment`] with optional open-set [`SpeakerAttribution`].
#[allow(clippy::too_many_arguments)]
pub fn sentence_line_fragment_with_speaker(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
    heard: Inline<NsTAIInterval>,
    sentence: &str,
    exclusive: Option<&ExclusiveRecipients>,
    publisher: Option<Id>,
    speaker: Option<&SpeakerAttribution>,
) -> Result<Fragment> {
    let (mut fragment, channel, user, utterance) =
        utterance_anchor(channel_external_id, user_external_id, start)?;
    let stamped = stamp_speaker_attribution(&mut fragment, speaker)?;
    let (tag, periods, recipients) = ExclusiveRecipients::stamp(
        exclusive,
        discord::kind_heard_sentence,
        discord::kind_exclusive_sentence,
    );
    let mut tags = BTreeSet::from([tag]);
    if let Some(unknown_tag) = stamped.unknown_tag {
        tags.insert(unknown_tag);
    }
    fragment += entity! { _ @
        metadata::tag*: tags,
        discord::message: utterance,
        discord::channel: channel,
        archive::author: user,
        archive::content: sentence.to_owned(),
        metadata::created_at: heard,
        discord::exclusive_period*: periods,
        discord::addressee*: recipients,
        discord::publisher?: publisher,
        discord::speaker_person?: stamped.person,
        discord::speaker_label?: stamped.label,
        discord::speaker_score?: stamped.score,
        discord::speaker_margin?: stamped.margin,
        discord::speaker_unknown_reason?: stamped.unknown_reason,
    };
    Ok(fragment)
}

/// The channel and user anchors and the stable anchor of the utterance
/// `user` began in `channel` at `start`, and their ids.
fn utterance_anchor(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
) -> Result<(Fragment, Id, Id, Id)> {
    let mut fragment = channel_fragment(channel_external_id)?;
    let channel = fragment.root().expect("intrinsic channel has one root");
    let author = user_fragment(user_external_id)?;
    let user = author.root().expect("intrinsic user anchor has one root");
    fragment += author;
    let anchor = entity! { _ @
        metadata::tag: discord::kind_utterance,
        discord::channel: channel,
        discord::user: user,
        metadata::created_at: start,
    };
    let utterance = anchor
        .root()
        .expect("intrinsic utterance anchor has one root");
    fragment += anchor;
    Ok((fragment, channel, user, utterance))
}

/// Somebody coming into or leaving a voice channel: what a presence notice
/// says happened ([`presence_fragment`]).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Presence {
    Joined,
    Left,
}

impl Presence {
    /// The tag of the notice's anchor.
    pub fn tag(self) -> Id {
        match self {
            Self::Joined => discord::kind_voice_joined,
            Self::Left => discord::kind_voice_left,
        }
    }

    /// What the member did, as a reader presents it: "<name> joined the
    /// voice channel", never as something they said or wrote.
    pub fn verb(self) -> &'static str {
        match self {
            Self::Joined => "joined",
            Self::Left => "left",
        }
    }
}

/// Somebody coming into or leaving a voice channel, as a system notice
/// there: the stable anchor of who came or went in which channel, seen when
/// (tagged [`Presence::tag`], since no snowflake names it), the observation
/// that makes it a message in the channel by that user with no content, and
/// the mark that it is a notice, not something the user said or wrote
/// ([`discord::kind_system_notice`]). `seen` is when it was seen, as the
/// point interval a message's `metadata::created_at` is. With the user's
/// name as Discord gave it, when it did, as a profile like a message
/// author's, and the channel and user anchors, so the fragment stands on its
/// own.
pub fn presence_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    name: Option<&str>,
    presence: Presence,
    seen: Inline<NsTAIInterval>,
) -> Result<Fragment> {
    presence_line_fragment(
        channel_external_id,
        user_external_id,
        name,
        presence,
        seen,
        None,
        None,
    )
}

/// [`presence_fragment`], published in an exclusive voice notification
/// period: the notice's observation is a [`discord::kind_exclusive_message`]
/// naming `exclusive`'s periods and recipients, never an
/// `archive::kind_message`.
pub fn exclusive_presence_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    name: Option<&str>,
    presence: Presence,
    seen: Inline<NsTAIInterval>,
    exclusive: &ExclusiveRecipients,
) -> Result<Fragment> {
    presence_line_fragment(
        channel_external_id,
        user_external_id,
        name,
        presence,
        seen,
        Some(exclusive),
        None,
    )
}

/// A presence line as `discord live` publishes it: shared (`exclusive`
/// None) or exclusive, with the [`discord::publisher`] that published it
/// when given.
pub fn presence_line_fragment(
    channel_external_id: &str,
    user_external_id: &str,
    name: Option<&str>,
    presence: Presence,
    seen: Inline<NsTAIInterval>,
    exclusive: Option<&ExclusiveRecipients>,
    publisher: Option<Id>,
) -> Result<Fragment> {
    let mut fragment = channel_fragment(channel_external_id)?;
    let channel = fragment.root().expect("intrinsic channel has one root");
    let member = user_fragment(user_external_id)?;
    let user = member.root().expect("intrinsic user anchor has one root");
    fragment += member;
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        fragment += entity! { _ @
            metadata::tag: discord::kind_user_profile,
            discord::user: user,
            archive::author_name: name.to_owned(),
        };
    }
    let anchor = entity! { _ @
        metadata::tag: presence.tag(),
        discord::channel: channel,
        discord::user: user,
        metadata::created_at: seen,
    };
    let notice = anchor
        .root()
        .expect("intrinsic presence anchor has one root");
    fragment += anchor;
    let (tag, periods, recipients) = ExclusiveRecipients::stamp(
        exclusive,
        archive::kind_message,
        discord::kind_exclusive_message,
    );
    fragment += entity! { _ @
        metadata::tag: tag,
        discord::message: notice,
        discord::channel: channel,
        archive::author: user,
        archive::content: String::new(),
        metadata::created_at: seen,
        discord::exclusive_period*: periods,
        discord::addressee*: recipients,
        discord::publisher?: publisher,
    };
    fragment += entity! { _ @
        metadata::tag: discord::kind_system_notice,
        discord::message: notice,
    };
    Ok(fragment)
}

pub fn channel_fragment(external_id: &str) -> Result<Fragment> {
    validate_snowflake(external_id).context("invalid Discord channel id")?;
    Ok(entity! { _ @
        metadata::tag: discord::kind_channel,
        discord::channel_id: external_id.to_owned(),
    })
}

pub fn user_fragment(external_id: &str) -> Result<Fragment> {
    validate_snowflake(external_id).context("invalid Discord user id")?;
    Ok(entity! { _ @
        metadata::tag: discord::kind_user,
        discord::user_id: external_id.to_owned(),
    })
}

/// The Discord user a bot token of this pile authenticates as: its stable
/// user anchor, and the fact that marks it as the pile's own account.
pub fn bot_account_fragment(user_external_id: &str) -> Result<Fragment> {
    let mut fragment = user_fragment(user_external_id)?;
    let user = fragment.root().expect("intrinsic user anchor has one root");
    fragment += entity! { _ @
        metadata::tag: discord::kind_bot_account,
        discord::user: user,
    };
    Ok(fragment)
}

/// Who the channel `channel_external_id` is addressed to: `addressees`
/// (Relations person anchors), the whole set, replacing the addressings of
/// the channel `replaces` names (its current ones, [`channel_addressing`]).
/// No addressee says the channel is addressed to nobody in particular. With
/// the channel's anchor, so the fragment stands on its own; and the
/// addressing's id.
pub fn channel_addressing_fragment(
    channel_external_id: &str,
    addressees: impl IntoIterator<Item = Id>,
    replaces: impl IntoIterator<Item = Id>,
) -> Result<(Fragment, Id)> {
    let mut fragment = channel_fragment(channel_external_id)?;
    let channel = fragment.root().expect("intrinsic channel has one root");
    let addressees: BTreeSet<Id> = addressees.into_iter().collect();
    let replaces: BTreeSet<Id> = replaces.into_iter().collect();
    let addressing = entity! { _ @
        metadata::tag: discord::kind_channel_addressing,
        discord::channel: channel,
        discord::addressee*: addressees,
        metadata::supersedes*: replaces,
    };
    let id = addressing
        .root()
        .expect("intrinsic channel addressing has one root");
    fragment += addressing;
    Ok((fragment, id))
}

/// Who one channel is addressed to now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelAddressing {
    /// The channel's addressings nothing replaces: ordinarily one, more when
    /// two were made without seeing each other.
    pub current: BTreeSet<Id>,
    /// Everybody the current addressings name. Empty: nobody in particular.
    pub addressees: BTreeSet<Id>,
}

/// Who each addressed channel is addressed to, by the handle of the
/// channel's Discord id: the addressees of every addressing of the channel
/// that no addressing replaces, all of them when two stand side by side
/// (neither is the answer alone). A channel never addressed is not here; one
/// whose current addressing names nobody is here with no addressee.
pub fn channel_addressing<P: TriblePattern>(facts: &P) -> BTreeMap<TextHandle, ChannelAddressing> {
    let records: Vec<(Id, TextHandle)> = find!(
        (record: Id, channel_id: TextHandle),
        pattern!(facts, [
            {
                ?record @
                metadata::tag: discord::kind_channel_addressing,
                discord::channel: _?channel,
            },
            { _?channel @ discord::channel_id: ?channel_id },
        ])
    )
    .collect();
    let current = latest(
        facts,
        metadata::supersedes.id(),
        records.iter().map(|(record, _)| *record),
    );
    let mut channels: BTreeMap<TextHandle, ChannelAddressing> = BTreeMap::new();
    for (record, channel_id) in records {
        if !current.contains(&record) {
            continue;
        }
        let entry = channels.entry(channel_id).or_default();
        entry.current.insert(record);
        entry.addressees.extend(find!(
            addressee: Id,
            pattern!(facts, [{ record @ discord::addressee: ?addressee }])
        ));
    }
    channels
}

/// A request by `requester` (a Relations person anchor) for exclusive voice
/// notifications in the channel `channel_external_id`
/// ([`discord::kind_exclusive_voice_request`]), made at `now` and active
/// until `end`; with the channel's anchor, so the fragment stands on its own;
/// and the period's id. An end before `now` makes a period that covers
/// nothing.
pub fn exclusive_request_fragment(
    channel_external_id: &str,
    requester: Id,
    now: Epoch,
    end: Epoch,
) -> Result<(Fragment, Id)> {
    let mut fragment = channel_fragment(channel_external_id)?;
    let channel = fragment.root().expect("intrinsic channel has one root");
    let during: Inline<NsTAIInterval> = (now, end.max(now))
        .try_to_inline()
        .map_err(|error| anyhow::anyhow!("encode exclusive period: {error:?}"))?;
    let period = entity! { _ @
        metadata::tag: discord::kind_exclusive_voice_request,
        discord::channel: channel,
        discord::addressee: requester,
        discord::exclusive_during: during,
        metadata::created_at: crate::clock::point(now)?,
    };
    let id = period
        .root()
        .expect("intrinsic exclusive voice request has one root");
    fragment += period;
    Ok((fragment, id))
}

/// The end of the exclusive voice periods `periods`
/// ([`discord::kind_exclusive_voice_end`]), written at `now` and saying they
/// end at `end`; and the end record's id. A reader takes an `end` before
/// `now` as `now`.
pub fn exclusive_end_fragment(
    periods: impl IntoIterator<Item = Id>,
    now: Epoch,
    end: Epoch,
) -> Result<(Fragment, Id)> {
    let periods: BTreeSet<Id> = periods.into_iter().collect();
    let end_record = entity! { _ @
        metadata::tag: discord::kind_exclusive_voice_end,
        discord::exclusive_period*: periods,
        discord::ended_at: crate::clock::point(end)?,
        metadata::created_at: crate::clock::point(now)?,
    };
    let id = end_record
        .root()
        .expect("intrinsic exclusive voice end has one root");
    Ok((end_record.into(), id))
}

/// The [`discord::publisher`] id of a `discord live` that writes with the
/// pile signing key whose public half is `verifying_key`: stable across its
/// restarts, different for any other writer.
pub fn publisher_id(verifying_key: &[u8]) -> Id {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"faculties discord publisher ");
    hasher.update(verifying_key);
    let digest = hasher.finalize();
    let mut raw = [0u8; 16];
    raw.copy_from_slice(&digest.as_bytes()[..16]);
    raw[0] |= 1;
    Id::new(raw).expect("a nonzero id")
}

/// That `discord live` (the bot user `publisher_user_external_id`, the
/// [`discord::publisher`] `publisher`) applied
/// the exclusive voice period `period` at `at`
/// ([`discord::kind_exclusive_voice_applied`]): from then on it publishes
/// lines in the period's channel for the period's recipients. With the
/// user's anchor, so the fragment stands on its own; and the record's id.
pub fn exclusive_applied_fragment(
    period: Id,
    publisher_user_external_id: &str,
    publisher: Id,
    at: Epoch,
) -> Result<(Fragment, Id)> {
    let mut fragment = user_fragment(publisher_user_external_id)?;
    let user = fragment.root().expect("intrinsic user anchor has one root");
    let applied = entity! { _ @
        metadata::tag: discord::kind_exclusive_voice_applied,
        discord::exclusive_period: period,
        discord::user: user,
        discord::publisher: publisher,
        metadata::created_at: crate::clock::point(at)?,
    };
    let id = applied
        .root()
        .expect("intrinsic exclusive voice applied record has one root");
    fragment += applied;
    Ok((fragment, id))
}

/// One exclusive voice notification period as a reader sees it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExclusivePeriod {
    pub id: Id,
    /// The channel's Discord id, the way an addressing names it.
    pub channel_id: TextHandle,
    pub recipients: BTreeSet<Id>,
    /// When it was requested, in TAI nanoseconds.
    pub start: i128,
    /// When it ends: its own end, brought forward by the earliest end record
    /// that names it, each record's end taken as no earlier than when the
    /// record was written, and never before `start`.
    pub end: i128,
    /// The end records that brought the end forward, when any did.
    pub ended_by: BTreeSet<Id>,
    /// When a `discord live` first applied it, if one has: until then it is
    /// only requested (pending), and nothing is published for it.
    pub applied_at: Option<i128>,
    /// The publishers (bot user anchors) that applied it.
    pub applied_by: BTreeSet<Id>,
    /// The [`discord::publisher`] ids that applied it: one, in the
    /// deployment this supports. Lines in it are presented only when their
    /// publisher is that one.
    pub applied_publishers: BTreeSet<Id>,
}

impl ExclusivePeriod {
    /// Whether it was applied and stood at `at`: a line that began then
    /// began in it.
    pub fn covers(&self, at: i128) -> bool {
        self.applied_at.is_some_and(|applied| applied <= at) && at <= self.end
    }

    /// Whether it was applied and stood at any moment from `from` to `to`.
    pub fn touches(&self, from: i128, to: i128) -> bool {
        self.applied_at.is_some_and(|applied| applied <= to) && from <= self.end
    }
}

/// Every exclusive voice period of the collection, with its end as end
/// records leave it and when it was first applied. A request written without
/// an end, or with several channels, is not one this reader can honour and
/// is left out: it makes nothing exclusive.
pub fn exclusive_periods<P: TriblePattern>(facts: &P) -> Vec<ExclusivePeriod> {
    let mut periods: BTreeMap<Id, Vec<(TextHandle, i128, i128)>> = BTreeMap::new();
    for (period, channel_id, during) in find!(
        (period: Id, channel_id: TextHandle, during: Inline<NsTAIInterval>),
        pattern!(facts, [
            {
                ?period @
                metadata::tag: discord::kind_exclusive_voice_request,
                discord::channel: _?channel,
                discord::exclusive_during: ?during,
            },
            { _?channel @ discord::channel_id: ?channel_id },
        ])
    ) {
        let Ok((start, end)) = during.try_from_inline::<(Epoch, Epoch)>() else {
            continue;
        };
        periods.entry(period).or_default().push((
            channel_id,
            start.to_tai_duration().total_nanoseconds(),
            end.to_tai_duration().total_nanoseconds(),
        ));
    }
    let mut ends: BTreeMap<Id, Vec<(Id, i128)>> = BTreeMap::new();
    for (end_record, period, at, written) in find!(
        (end_record: Id, period: Id, at: Inline<NsTAIInterval>, written: Inline<NsTAIInterval>),
        pattern!(facts, [{
            ?end_record @
            metadata::tag: discord::kind_exclusive_voice_end,
            discord::exclusive_period: ?period,
            discord::ended_at: ?at,
            metadata::created_at: ?written,
        }])
    ) {
        ends.entry(period)
            .or_default()
            .push((end_record, interval_key(at).max(interval_key(written))));
    }
    let mut applied: BTreeMap<Id, (i128, BTreeSet<Id>)> = BTreeMap::new();
    for (period, user, at) in find!(
        (period: Id, user: Id, at: Inline<NsTAIInterval>),
        pattern!(facts, [{
            _?record @
            metadata::tag: discord::kind_exclusive_voice_applied,
            discord::exclusive_period: ?period,
            discord::user: ?user,
            metadata::created_at: ?at,
        }])
    ) {
        let at = interval_key(at);
        let entry = applied.entry(period).or_insert((at, BTreeSet::new()));
        entry.0 = entry.0.min(at);
        entry.1.insert(user);
    }
    let mut publishers: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (period, publisher) in find!(
        (period: Id, publisher: Id),
        pattern!(facts, [{
            _?record @
            metadata::tag: discord::kind_exclusive_voice_applied,
            discord::exclusive_period: ?period,
            discord::publisher: ?publisher,
        }])
    ) {
        publishers.entry(period).or_default().insert(publisher);
    }
    let mut current = Vec::new();
    for (id, mut spans) in periods {
        // One channel and one span: anything else is not honoured.
        spans.sort();
        spans.dedup();
        let [(channel_id, start, end)] = spans.as_slice() else {
            continue;
        };
        let recipients: BTreeSet<Id> = find!(
            recipient: Id,
            pattern!(facts, [{ id @ discord::addressee: ?recipient }])
        )
        .collect();
        let mut end = *end;
        let mut ended_by = BTreeSet::new();
        for (end_record, at) in ends.get(&id).into_iter().flatten() {
            let at = (*at).max(*start);
            if at < end {
                end = at;
                ended_by.clear();
            }
            if at == end {
                ended_by.insert(*end_record);
            }
        }
        let (applied_at, applied_by) = match applied.remove(&id) {
            // Applied no earlier than requested; one applied after its end
            // applied nothing.
            Some((at, by)) if at.max(*start) <= end => (Some(at.max(*start)), by),
            _ => (None, BTreeSet::new()),
        };
        let applied_publishers = if applied_at.is_some() {
            publishers.remove(&id).unwrap_or_default()
        } else {
            BTreeSet::new()
        };
        current.push(ExclusivePeriod {
            id,
            channel_id: *channel_id,
            recipients,
            start: *start,
            end,
            ended_by,
            applied_at,
            applied_by,
            applied_publishers,
        });
    }
    current
}

/// The period `discord live` should apply next in the channel
/// `channel_external_id` at `now`: a channel has one holder at a time, so
/// none while an applied period stands there; otherwise the earliest
/// requested one not yet applied and not yet ended.
pub fn exclusive_period_to_apply<P: TriblePattern>(
    facts: &P,
    channel_external_id: &str,
    now: i128,
) -> Option<Id> {
    let channel: TextHandle = channel_external_id.to_owned().to_blob().get_handle();
    let periods: Vec<ExclusivePeriod> = exclusive_periods(facts)
        .into_iter()
        .filter(|period| period.channel_id == channel && period.end > now)
        .collect();
    if periods.iter().any(|period| period.applied_at.is_some()) {
        return None;
    }
    periods
        .iter()
        .min_by_key(|period| (period.start, period.id))
        .map(|period| period.id)
}

/// The audience an utterance (by its anchor) was given by the exclusive
/// observations already published for it, messages and sentences alike:
/// their periods, and only the recipients every one of them names. None
/// when none of its observations is exclusive.
pub fn utterance_audience<P: TriblePattern>(facts: &P, anchor: Id) -> Option<ExclusiveRecipients> {
    let mut audience: Option<ExclusiveRecipients> = None;
    for tag in [
        discord::kind_exclusive_message,
        discord::kind_exclusive_sentence,
    ] {
        for observation in find!(
            observation: Id,
            pattern!(facts, [{
                ?observation @ metadata::tag: &tag, discord::message: anchor,
            }])
        ) {
            let periods: BTreeSet<Id> = find!(
                period: Id,
                pattern!(facts, [{ observation @ discord::exclusive_period: ?period }])
            )
            .collect();
            let recipients: BTreeSet<Id> = find!(
                recipient: Id,
                pattern!(facts, [{ observation @ discord::addressee: ?recipient }])
            )
            .collect();
            audience = Some(match audience {
                None => ExclusiveRecipients {
                    periods,
                    recipients,
                },
                Some(earlier) => ExclusiveRecipients {
                    periods: earlier.periods.union(&periods).copied().collect(),
                    recipients: earlier
                        .recipients
                        .intersection(&recipients)
                        .copied()
                        .collect(),
                },
            });
        }
    }
    audience
}

/// Whom a line `discord live` publishes in the channel `channel_external_id`
/// notifies. `from` is when the utterance began (or the change was seen),
/// `to` is now, `anchor` the utterance's anchor (none for a join or leave),
/// and `complete` whether the publisher's read of the collection was whole.
///
/// - Read incomplete: withheld (an empty audience: an exclusive line that
///   notifies nobody), since the part not read could contain a period.
/// - No applied period stood at any moment from `from` to `to`: shared
///   (None).
/// - One applied period held the whole span: its recipients.
/// - Otherwise the span crossed a change of holder (one to another, held to
///   shared, shared to held: it began before the period was applied, or is
///   published after it ended): the intersection of who held for the whole
///   span, which is nobody, so it is withheld. No capture end is trusted,
///   so a final published after its period ended is withheld too.
///
/// An utterance that already has exclusive observations keeps their
/// audience: the result is narrowed to it (an empty fresh audience stays
/// empty) and is never shared, so neither a later sentence nor the final,
/// nor a restart, publishes an ordinary copy of what was restricted.
pub fn line_audience<P: TriblePattern>(
    facts: &P,
    channel_external_id: &str,
    anchor: Option<Id>,
    from: i128,
    to: i128,
    complete: bool,
) -> Option<ExclusiveRecipients> {
    let fresh = if complete {
        let channel: TextHandle = channel_external_id.to_owned().to_blob().get_handle();
        let periods: Vec<ExclusivePeriod> = exclusive_periods(facts)
            .into_iter()
            .filter(|period| period.channel_id == channel)
            .collect();
        // Every applied period that stood at any moment of the line's span,
        // from when it began to now.
        let touching: Vec<&ExclusivePeriod> = periods
            .iter()
            .filter(|period| period.touches(from, to))
            .collect();
        match touching.as_slice() {
            [] => None,
            // One period held the whole span: its recipients.
            [period] if period.covers(from) && period.covers(to) => Some(ExclusiveRecipients {
                periods: BTreeSet::from([period.id]),
                recipients: period.recipients.clone(),
            }),
            // The span crosses a change of holder (one to another, held to
            // shared or shared to held), or two publishers raced: the
            // intersection of who held for the whole span, which is nobody.
            _ => Some(ExclusiveRecipients::default()),
        }
    } else {
        Some(ExclusiveRecipients::default())
    };
    let frozen = anchor.and_then(|anchor| utterance_audience(facts, anchor));
    match (frozen, fresh) {
        (None, fresh) => fresh,
        (Some(frozen), None) => Some(frozen),
        (Some(frozen), Some(fresh)) => Some(ExclusiveRecipients {
            periods: frozen.periods.union(&fresh.periods).copied().collect(),
            recipients: frozen
                .recipients
                .intersection(&fresh.recipients)
                .copied()
                .collect(),
        }),
    }
}

/// The anchor of the utterance user `user_external_id` began at `start` in
/// the channel `channel_external_id`: the one its sentences and its final
/// message share.
pub fn utterance_id(
    channel_external_id: &str,
    user_external_id: &str,
    start: Inline<NsTAIInterval>,
) -> Result<Id> {
    Ok(utterance_anchor(channel_external_id, user_external_id, start)?.3)
}

/// Discord's epoch, in milliseconds since the Unix epoch.
pub const DISCORD_EPOCH_MS: u64 = 1_420_070_400_000;

/// Where `discord live`'s intake begins in a channel: `floor` is the message
/// id nothing at or below which it stores, and the channel is heard from the
/// first millisecond that lets in ([`heard_from`]). With the channel's
/// anchor, so the fragment stands on its own.
pub fn intake_fragment(channel_external_id: &str, floor: u64) -> Result<Fragment> {
    let mut fragment = channel_fragment(channel_external_id)?;
    let channel = fragment.root().expect("intrinsic channel has one root");
    fragment += entity! { _ @
        metadata::tag: discord::kind_intake,
        discord::channel: channel,
        discord::heard_from: heard_from(floor),
    };
    Ok(fragment)
}

/// The moment a channel whose intake begins above `floor` is heard from:
/// the millisecond of the first message id above it, as the point interval a
/// message's `metadata::created_at` is. A message is sent at or after it
/// exactly when its id is above the floor for a floor at the end of a
/// millisecond, as a configured channel's is; a DM channel's floor is one
/// below the message that began it, which is sent at that moment.
pub fn heard_from(floor: u64) -> Inline<NsTAIInterval> {
    let milliseconds = (floor.saturating_add(1) >> 22) + DISCORD_EPOCH_MS;
    // In whole milliseconds: a float would miss the timestamp by nanoseconds.
    let moment = Epoch::from_unix_duration(hifitime::Unit::Millisecond * milliseconds as i64);
    (moment, moment)
        .try_to_inline()
        .expect("point interval encodes")
}

pub fn interval_key(interval: Inline<NsTAIInterval>) -> i128 {
    let (lower, _): (Epoch, Epoch) = interval.try_from_inline().expect("valid TAI interval");
    lower.to_tai_duration().total_nanoseconds()
}

pub fn read_text(reader: &impl BlobStoreGet, handle: TextHandle, label: &str) -> Result<String> {
    let value: View<str> = reader
        .get(handle)
        .with_context(|| format!("read {label} blob {}", hex::encode_upper(handle.raw)))?;
    Ok(value.to_string())
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct RequiredMessageFields {
    anchor: Id,
    content: TextHandle,
    author: Id,
    created_at: Inline<NsTAIInterval>,
    channel: Id,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct SemanticState {
    fields: RequiredMessageFields,
    edited_at: BTreeSet<Inline<NsTAIInterval>>,
    reply_to: BTreeSet<Id>,
    attachments: BTreeSet<Id>,
    speaker_person: BTreeSet<Id>,
    speaker_unknown: bool,
    speaker_unknown_reason: BTreeSet<TextHandle>,
}

impl SemanticState {
    /// The official version time: the latest edit asserted for the state,
    /// else its creation.
    fn version_key(&self) -> i128 {
        self.edited_at
            .iter()
            .map(|at| interval_key(*at))
            .max()
            .unwrap_or_else(|| interval_key(self.fields.created_at))
    }
}

/// One distinct semantic state at the maximal official version timestamp for
/// a Discord message anchor.
///
/// Ordinarily `variant_count == 1`. If Discord supplied two different states
/// with the same maximal `edited_timestamp`, or one observation carries several
/// required projections (two contents, say), every state is returned and the
/// caller can expose the conflict instead of selecting one arbitrarily.
///
/// `edited_at` and `reply_to` are sets: the writer asserts at most one of each,
/// and a record that carries more is shown with all of them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SelectedMessageVersion {
    pub observation: Id,
    pub anchor: Id,
    pub content: TextHandle,
    pub author: Id,
    pub created_at: Inline<NsTAIInterval>,
    pub edited_at: BTreeSet<Inline<NsTAIInterval>>,
    pub channel: Id,
    pub reply_to: BTreeSet<Id>,
    pub attachments: BTreeSet<Id>,
    /// Somebody coming into or leaving a voice channel, when the message is
    /// that notice ([`presence_fragment`]): what to present instead of its
    /// (empty) content.
    pub presence: Option<Presence>,
    pub variant_index: usize,
    pub variant_count: usize,
    /// Where this state stands among the shown states of `observation`, and
    /// how many there are: several when one observation carries independent
    /// alternative values (two contents, say), which is not a divergence
    /// between observations.
    pub alternative_index: usize,
    pub alternative_count: usize,
}

/// Select the maximal official semantic version(s) of every message.
///
/// Identity is the full modeled semantic state, not a serialized REST payload.
/// Equal states collapse even if redundant provenance happened to give them
/// distinct entity ids; divergent maximal states remain visible.
///
/// The read never refuses because of what one record holds. Edits, reply
/// targets and attachments are facts about the observation, so each of its
/// required projections carries all of them; two projections are two shown
/// alternatives, and independent values are never paired with each other.
/// The latest version is chosen among observations of a message (an
/// observation's version being the latest time any of its projections
/// claims), and every projection of a chosen observation is shown.
pub fn select_messages<P>(
    facts: &P,
    channel_filter: Option<Id>,
    since: Option<Inline<NsTAIInterval>>,
) -> Result<Vec<SelectedMessageVersion>>
where
    P: TriblePattern,
{
    let since_key = since.map(interval_key);
    let mut required: BTreeMap<Id, BTreeSet<RequiredMessageFields>> = BTreeMap::new();
    // A line published in an exclusive voice period is a message to read
    // like any other: the period narrows whom it notifies, never who may
    // read it.
    for (observation, anchor, content, author, created_at, channel) in
        [archive::kind_message, discord::kind_exclusive_message]
            .into_iter()
            .flat_map(|tag| {
                find!(
                    (
                        observation: Id,
                        anchor: Id,
                        content: TextHandle,
                        author: Id,
                        created_at: Inline<NsTAIInterval>,
                        channel: Id,
                    ),
                    pattern!(facts, [{
                        ?observation @
                        metadata::tag: &tag,
                        discord::message: ?anchor,
                        archive::content: ?content,
                        archive::author: ?author,
                        metadata::created_at: ?created_at,
                        discord::channel: ?channel,
                    }])
                )
                .collect::<Vec<_>>()
            })
    {
        required
            .entry(observation)
            .or_default()
            .insert(RequiredMessageFields {
                anchor,
                content,
                author,
                created_at,
                channel,
            });
    }

    let mut edits: BTreeMap<Id, BTreeSet<Inline<NsTAIInterval>>> = BTreeMap::new();
    for (observation, edited_at) in find!(
        (observation: Id, edited_at: Inline<NsTAIInterval>),
        pattern!(facts, [{
            ?observation @
            metadata::tag: archive::kind_message,
            archive::edited_at: ?edited_at,
        }])
    ) {
        edits.entry(observation).or_default().insert(edited_at);
    }

    let mut replies: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (observation, reply_to) in find!(
        (observation: Id, reply_to: Id),
        pattern!(facts, [{
            ?observation @
            metadata::tag: archive::kind_message,
            archive::reply_to: ?reply_to,
        }])
    ) {
        replies.entry(observation).or_default().insert(reply_to);
    }

    let mut attachments: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (observation, attachment) in find!(
        (observation: Id, attachment: Id),
        pattern!(facts, [{
            ?observation @
            metadata::tag: archive::kind_message,
            archive::attachment: ?attachment,
        }])
    ) {
        attachments
            .entry(observation)
            .or_default()
            .insert(attachment);
    }

    let mut presences: BTreeMap<Id, Presence> = BTreeMap::new();
    for presence in [Presence::Joined, Presence::Left] {
        let tag = presence.tag();
        for anchor in find!(
            anchor: Id,
            pattern!(facts, [{ ?anchor @ metadata::tag: &tag }])
        ) {
            presences.insert(anchor, presence);
        }
    }

    let mut speaker_persons: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    let mut speaker_unknowns: BTreeSet<Id> = BTreeSet::new();
    let mut speaker_reasons: BTreeMap<Id, BTreeSet<TextHandle>> = BTreeMap::new();
    for tag in [archive::kind_message, discord::kind_exclusive_message] {
        for (observation, person) in find!(
            (observation: Id, person: Id),
            pattern!(facts, [{
                ?observation @
                metadata::tag: &tag,
                discord::speaker_person: ?person,
            }])
        ) {
            speaker_persons
                .entry(observation)
                .or_default()
                .insert(person);
        }
        for observation in find!(
            observation: Id,
            pattern!(facts, [{
                ?observation @
                metadata::tag: &tag,
                metadata::tag: discord::kind_speaker_unknown,
            }])
        ) {
            speaker_unknowns.insert(observation);
        }
        for (observation, reason) in find!(
            (observation: Id, reason: TextHandle),
            pattern!(facts, [{
                ?observation @
                metadata::tag: &tag,
                discord::speaker_unknown_reason: ?reason,
            }])
        ) {
            speaker_reasons
                .entry(observation)
                .or_default()
                .insert(reason);
        }
    }

    let mut by_anchor: BTreeMap<Id, BTreeMap<SemanticState, BTreeSet<Id>>> = BTreeMap::new();
    // The version of one observation of a message: the latest time any of its
    // projections claims. Versions are compared between observations, so the
    // alternatives one observation carries never hide each other.
    let mut versions: BTreeMap<(Id, Id), i128> = BTreeMap::new();
    for (observation, candidates) in required {
        let edited_at = edits.remove(&observation).unwrap_or_default();
        let reply_to = replies.remove(&observation).unwrap_or_default();
        let attachments = attachments.remove(&observation).unwrap_or_default();
        let speaker_person = speaker_persons.remove(&observation).unwrap_or_default();
        let speaker_unknown = speaker_unknowns.contains(&observation);
        let speaker_unknown_reason = speaker_reasons.remove(&observation).unwrap_or_default();
        for fields in candidates {
            let anchor = fields.anchor;
            let state = SemanticState {
                fields,
                edited_at: edited_at.clone(),
                reply_to: reply_to.clone(),
                attachments: attachments.clone(),
                speaker_person: speaker_person.clone(),
                speaker_unknown,
                speaker_unknown_reason: speaker_unknown_reason.clone(),
            };
            let version = versions.entry((anchor, observation)).or_insert(i128::MIN);
            *version = (*version).max(state.version_key());
            by_anchor
                .entry(anchor)
                .or_default()
                .entry(state)
                .or_default()
                .insert(observation);
        }
    }

    let mut selected = Vec::new();
    for (anchor, states) in by_anchor {
        let version = |observation: &Id| versions[&(anchor, *observation)];
        let maximal_time = states
            .values()
            .flatten()
            .map(version)
            .max()
            .expect("message anchor group is non-empty");
        // Every state of a latest observation is shown, whichever time it
        // claims itself.
        let maximal = states
            .into_iter()
            .filter(|(_, observations)| {
                observations
                    .iter()
                    .any(|observation| version(observation) == maximal_time)
            })
            .collect::<Vec<_>>();
        let variant_count = maximal.len();
        // The observation each shown state is reported under, and where the
        // state stands among that observation's shown alternatives.
        let reported = maximal
            .iter()
            .map(|(_, observations)| {
                *observations
                    .iter()
                    .find(|observation| version(observation) == maximal_time)
                    .expect("a shown state has a latest observation")
            })
            .collect::<Vec<_>>();
        let alternative = |variant_index: usize| {
            let observation = reported[variant_index];
            let index = reported[..variant_index]
                .iter()
                .filter(|other| **other == observation)
                .count();
            let count = reported
                .iter()
                .filter(|other| **other == observation)
                .count();
            (observation, index, count)
        };
        for (variant_index, (state, _)) in maximal.into_iter().enumerate() {
            let (observation, alternative_index, alternative_count) = alternative(variant_index);
            if channel_filter.is_some_and(|channel| state.fields.channel != channel) {
                continue;
            }
            if since_key.is_some_and(|floor| interval_key(state.fields.created_at) < floor) {
                continue;
            }
            selected.push(SelectedMessageVersion {
                // A latest observation carrying this state, not an older one
                // that happens to carry it too.
                observation,
                anchor,
                content: state.fields.content,
                author: state.fields.author,
                created_at: state.fields.created_at,
                edited_at: state.edited_at,
                channel: state.fields.channel,
                reply_to: state.reply_to,
                attachments: state.attachments,
                presence: presences.get(&anchor).copied(),
                variant_index,
                variant_count,
                alternative_index,
                alternative_count,
            });
        }
    }
    selected.sort_by_key(|row| {
        (
            interval_key(row.created_at),
            row.anchor,
            row.variant_index,
            row.observation,
        )
    });
    Ok(selected)
}

/// Deterministic, honest labels for stable user anchors.
///
/// Discord's REST message object does not version profile fields. If several
/// names have been observed, all distinct names are shown rather than making a
/// false latest-name claim. An anchor without names is labelled by its
/// external ids, all of them if a record gave it several; a profile naming an
/// anchor nobody typed as a user is still labelled by its names.
pub fn user_labels<P>(facts: &P, reader: &impl BlobStoreGet) -> Result<BTreeMap<Id, String>>
where
    P: TriblePattern,
{
    let mut names: BTreeMap<Id, BTreeSet<String>> = BTreeMap::new();
    for (user, handle) in find!(
        (user: Id, handle: TextHandle),
        pattern!(facts, [{
            _?profile @
            metadata::tag: discord::kind_user_profile,
            discord::user: ?user,
            archive::author_name: ?handle,
        }])
    ) {
        names.entry(user).or_default().insert(read_text(
            reader,
            handle,
            "Discord observed user name",
        )?);
    }

    let mut external: BTreeMap<Id, BTreeSet<String>> = BTreeMap::new();
    for (user, handle) in find!(
        (user: Id, handle: TextHandle),
        pattern!(facts, [{
            ?user @
            metadata::tag: discord::kind_user,
            discord::user_id: ?handle,
        }])
    ) {
        external
            .entry(user)
            .or_default()
            .insert(read_text(reader, handle, "Discord user id")?);
    }

    let mut labels = joined_labels(external);
    labels.extend(joined_labels(names));
    Ok(labels)
}

pub fn channel_labels<P>(facts: &P, reader: &impl BlobStoreGet) -> Result<BTreeMap<Id, String>>
where
    P: TriblePattern,
{
    let mut values: BTreeMap<Id, BTreeSet<String>> = BTreeMap::new();
    for (channel, handle) in find!(
        (channel: Id, handle: TextHandle),
        pattern!(facts, [{
            ?channel @
            metadata::tag: discord::kind_channel,
            discord::channel_id: ?handle,
        }])
    ) {
        values
            .entry(channel)
            .or_default()
            .insert(read_text(reader, handle, "Discord channel id")?);
    }
    Ok(joined_labels(values))
}

/// Every distinct value of an anchor, in order, joined: several values are
/// shown together rather than one chosen.
fn joined_labels(values: BTreeMap<Id, BTreeSet<String>>) -> BTreeMap<Id, String> {
    values
        .into_iter()
        .map(|(id, values)| (id, values.into_iter().collect::<Vec<_>>().join(" / ")))
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct CoverageInterval {
    pub after_exclusive: u64,
    pub through_inclusive: u64,
    pub baseline: bool,
}

impl CoverageInterval {
    pub fn new(after_exclusive: u64, through_inclusive: u64, baseline: bool) -> Result<Self> {
        if after_exclusive >= through_inclusive {
            bail!(
                "Discord coverage interval must be non-empty: ({after_exclusive}, {through_inclusive}]"
            );
        }
        Ok(Self {
            after_exclusive,
            through_inclusive,
            baseline,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CoverageFrontier {
    pub floor_exclusive: u64,
    pub through_inclusive: u64,
}

type CoverageReceipts = BTreeMap<Id, (bool, BTreeSet<(u64, u64)>)>;

/// Return the connected cover rooted at the canonical oldest baseline.
///
/// The smallest `after_exclusive` fixes the collection's lower scope boundary.
/// Baselines with that same floor overlap and join normally. A concurrently
/// published later baseline remains evidence, but cannot silently narrow the
/// established scope or skip the gap before it. Adding a still-older baseline
/// may therefore conservatively move the effective frontier backwards until
/// stored intervals connect the newly expanded scope. The interval evidence
/// remains monotone; only the derived continuous-coverage frontier changes as
/// its obligation expands. This is fail-closed rather than a false
/// completeness claim.
pub fn connected_frontier(intervals: &[CoverageInterval]) -> Option<CoverageFrontier> {
    let floor = intervals
        .iter()
        .filter(|interval| interval.baseline)
        .map(|interval| interval.after_exclusive)
        .min()?;
    let frontier = intervals
        .iter()
        .filter(|interval| interval.baseline && interval.after_exclusive == floor)
        .map(|interval| interval.through_inclusive)
        .max()?;
    Some(CoverageFrontier {
        floor_exclusive: floor,
        through_inclusive: reach(intervals, frontier),
    })
}

/// How far the intervals cover continuously from `start`: through every
/// interval that begins at or before where the ones before it reached, or
/// `start` itself when none does. Intervals entirely below `start` play no
/// part.
pub fn reach(intervals: &[CoverageInterval], start: u64) -> u64 {
    let mut ordered = intervals.to_vec();
    ordered.sort_by_key(|interval| (interval.after_exclusive, interval.through_inclusive));
    let mut frontier = start;
    for interval in ordered {
        if interval.after_exclusive <= frontier && interval.through_inclusive > frontier {
            frontier = interval.through_inclusive;
        }
    }
    frontier
}

pub fn channel_coverage<P>(facts: &P, channel: Id) -> Result<Option<CoverageFrontier>>
where
    P: TriblePattern,
{
    Ok(connected_frontier(&channel_intervals(facts, channel)?))
}

/// Every coverage interval, baseline or forward, recorded for `channel`.
pub fn channel_intervals<P>(facts: &P, channel: Id) -> Result<Vec<CoverageInterval>>
where
    P: TriblePattern,
{
    let mut by_receipt = CoverageReceipts::new();
    collect_intervals(
        facts,
        channel,
        discord::kind_ingestion_baseline,
        true,
        &mut by_receipt,
    )?;
    collect_intervals(
        facts,
        channel,
        discord::kind_ingestion_receipt,
        false,
        &mut by_receipt,
    )?;

    let mut intervals = Vec::with_capacity(by_receipt.len());
    for (receipt, (baseline, endpoints)) in by_receipt {
        if endpoints.len() != 1 {
            bail!(
                "Discord coverage receipt {receipt:X} has {} conflicting endpoint pairs",
                endpoints.len()
            );
        }
        let (after, through) = endpoints.into_iter().next().expect("one endpoint pair");
        intervals.push(CoverageInterval::new(after, through, baseline)?);
    }
    Ok(intervals)
}

fn collect_intervals<P>(
    facts: &P,
    channel: Id,
    kind: Id,
    baseline: bool,
    output: &mut CoverageReceipts,
) -> Result<()>
where
    P: TriblePattern,
{
    for (receipt, after, through) in find!(
        (
            receipt: Id,
            after: Inline<U256BE>,
            through: Inline<U256BE>,
        ),
        pattern!(facts, [{
            ?receipt @
            metadata::tag: &kind,
            discord::channel: &channel,
            discord::receipt_after_exclusive: ?after,
            discord::receipt_through_inclusive: ?through,
        }])
    ) {
        let after = u64::try_from_inline(&after)
            .map_err(|_| anyhow::anyhow!("Discord coverage lower endpoint exceeds u64"))?;
        let through = u64::try_from_inline(&through)
            .map_err(|_| anyhow::anyhow!("Discord coverage upper endpoint exceeds u64"))?;
        let entry = output
            .entry(receipt)
            .or_insert_with(|| (baseline, BTreeSet::new()));
        if entry.0 != baseline {
            bail!("Discord coverage receipt {receipt:X} is both baseline and forward");
        }
        entry.1.insert((after, through));
    }
    Ok(())
}

pub fn coverage_fragment(channel: Id, interval: CoverageInterval) -> Fragment {
    let kind = if interval.baseline {
        discord::kind_ingestion_baseline
    } else {
        discord::kind_ingestion_receipt
    };
    entity! { _ @
        metadata::tag: kind,
        discord::channel: channel,
        discord::receipt_after_exclusive: interval.after_exclusive,
        discord::receipt_through_inclusive: interval.through_inclusive,
    }
}

/// How long before the speaker starts a request may have been made and
/// still be played: one made earlier and never settled is failed as stale
/// instead ([`say_turn`]). Long enough to cover the resident process's own
/// restart (systemd waits 30 s) and a voice load; short enough that a line
/// asked for while the voice was down for a long time is not played into a
/// conversation that has moved on.
pub const SAY_STALE: std::time::Duration = std::time::Duration::from_secs(120);

/// A guild's stable anchor, as Discord's snowflake names it.
pub fn guild_fragment(external_id: &str) -> Result<Fragment> {
    validate_snowflake(external_id).context("invalid Discord guild id")?;
    Ok(entity! { _ @
        metadata::tag: discord::kind_guild,
        discord::guild_id: external_id.to_owned(),
    })
}

/// Where a say request is heard: exactly one place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SayPlace {
    /// A Discord voice channel, by its snowflake, and its guild when the asker
    /// named it.
    Channel {
        guild: Option<String>,
        channel: String,
    },
    /// A room, by the name the owner's room speaker is configured with
    /// ([`discord::say_place`]).
    Room(String),
}

impl SayPlace {
    /// The Discord voice channel `channel`, with no guild named.
    pub fn channel(channel: impl Into<String>) -> Self {
        Self::Channel {
            guild: None,
            channel: channel.into(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Channel { guild, channel } => {
                validate_snowflake(channel).context("invalid Discord channel id")?;
                if let Some(guild) = guild {
                    validate_snowflake(guild).context("invalid Discord guild id")?;
                }
            }
            Self::Room(room) => anyhow::ensure!(
                !room.is_empty()
                    && room.len() <= 64
                    && room
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
                "the room {room:?} is not a plain name"
            ),
        }
        Ok(())
    }
}

impl std::fmt::Display for SayPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Channel { channel, .. } => write!(f, "voice channel {channel}"),
            Self::Room(room) => write!(f, "room {room}"),
        }
    }
}

/// A request that `text` be spoken at `place` ([`discord::kind_say_request`]):
/// in a Discord voice channel, which `discord live` plays, or in a room, which
/// the owner's room speaker plays through its body. It is asked at `at` by
/// `persona` when known, with its delivery `options`. The words are an Archive
/// content fact (text, out) linked through [`discord::says`]. A channel request
/// carries the channel (and guild) anchors, so the fragment stands on its own;
/// its root is the request, and the place is part of its identity.
pub fn say_request_fragment(
    place: &SayPlace,
    text: &str,
    options: &crate::voice::options::SpeechOptions,
    persona: Option<&str>,
    at: Inline<NsTAIInterval>,
) -> Result<(Fragment, Id)> {
    anyhow::ensure!(!text.trim().is_empty(), "a line to say must not be empty");
    options.validate()?;
    place.validate()?;
    let mut fragment = Fragment::empty();
    let (channel, guild, room) = match place {
        SayPlace::Channel { guild, channel } => {
            let anchor = channel_fragment(channel)?;
            let channel = anchor.root().expect("intrinsic channel has one root");
            fragment += anchor;
            let guild = match guild {
                Some(guild) => {
                    let anchor = guild_fragment(guild)?;
                    let id = anchor.root().expect("intrinsic guild has one root");
                    fragment += anchor;
                    Some(id)
                }
                None => None,
            };
            (Some(channel), guild, None)
        }
        SayPlace::Room(room) => (None, None, Some(room.as_str())),
    };
    let words = crate::blockdag::text_fact(
        crate::schemas::blockdag::content_fact::modality::TEXT,
        crate::schemas::blockdag::content_fact::direction::OUT,
        text,
    )?;
    let says = words.root().context("a text fact has one root")?;
    fragment += words;
    let tags = std::iter::once(discord::kind_say_request).chain(
        options
            .clear_direction
            .then_some(discord::kind_say_clear_direction),
    );
    let request = entity! { _ @
        metadata::tag*: tags,
        discord::says: says,
        discord::channel?: channel,
        discord::guild?: guild,
        discord::say_place?: room,
        discord::speech_direction?: options.direction.as_deref(),
        discord::speech_cfg_scale?: options.cfg_scale.map(f64::from),
        archive::author_name?: persona.filter(|persona| !persona.is_empty()),
        metadata::created_at: at,
    };
    let id = request.root().expect("intrinsic say request has one root");
    fragment += request;
    Ok((fragment, id))
}

/// What became of a say request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SayOutcome<'a> {
    /// A speaker took it and began to play it; it is not settled yet.
    Started,
    /// Its audio played to the end in the voice channel: the playback
    /// track completed, which says nothing about whether anyone heard it.
    Played,
    /// It will not be played, for the reason given.
    Failed(&'a str),
}

/// The outcome `outcome` of the say request `request`, recorded at `at`.
pub fn say_outcome_fragment(
    request: Id,
    outcome: SayOutcome<'_>,
    at: Inline<NsTAIInterval>,
) -> Fragment {
    let (tag, reason) = match outcome {
        SayOutcome::Started => (discord::kind_say_started, None),
        SayOutcome::Played => (discord::kind_say_played, None),
        SayOutcome::Failed(reason) => (discord::kind_say_failed, Some(reason)),
    };
    entity! { _ @
        metadata::tag: tag,
        discord::say_request: request,
        metadata::created_at: at,
        metadata::description?: reason,
    }
}

/// A say request no outcome has settled yet, as a speaker reads it.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingSay {
    pub request: Id,
    pub requested_at: Inline<NsTAIInterval>,
    pub text: String,
    pub options: crate::voice::options::SpeechOptions,
    /// The latest time a speaker began to play it, if one did.
    pub started_at: Option<Inline<NsTAIInterval>>,
}

/// The say requests for `place` that no outcome has settled
/// ([`discord::kind_say_played`], [`discord::kind_say_failed`]), oldest first.
/// A request whose words cannot be read here is passed over, not refused, and
/// so is one that names both a voice channel and a room (only a merge of two
/// writers can make one): it is withheld from both, and named.
pub fn unsettled_say_requests<P>(
    facts: &P,
    reader: &impl BlobStoreGet,
    place: &SayPlace,
) -> Result<Vec<PendingSay>>
where
    P: TriblePattern,
{
    place.validate()?;
    let mut requests: BTreeMap<Id, (Inline<NsTAIInterval>, TextHandle)> = BTreeMap::new();
    let mut keep = |request: Id, at: Inline<NsTAIInterval>, text: TextHandle| {
        // An entity is open: should it carry two times, it was asked at
        // the earliest.
        let entry = requests.entry(request).or_insert((at, text));
        if interval_key(at) < interval_key(entry.0) {
            *entry = (at, text);
        }
    };
    match place {
        SayPlace::Channel { channel, .. } => {
            let channel_id: TextHandle = channel.clone().to_blob().get_handle();
            for (request, at, text) in find!(
                (request: Id, at: Inline<NsTAIInterval>, text: TextHandle),
                pattern!(facts, [
                    { _?channel @ discord::channel_id: channel_id },
                    {
                        ?request @
                        metadata::tag: discord::kind_say_request,
                        discord::channel: _?channel,
                        discord::says: _?words,
                        metadata::created_at: ?at,
                    },
                    { _?words @ crate::schemas::blockdag::content_fact::payload: ?text },
                ])
            ) {
                keep(request, at, text);
            }
        }
        SayPlace::Room(room) => {
            let room: TextHandle = room.clone().to_blob().get_handle();
            for (request, at, text) in find!(
                (request: Id, at: Inline<NsTAIInterval>, text: TextHandle),
                pattern!(facts, [
                    {
                        ?request @
                        metadata::tag: discord::kind_say_request,
                        discord::say_place: room,
                        discord::says: _?words,
                        metadata::created_at: ?at,
                    },
                    { _?words @ crate::schemas::blockdag::content_fact::payload: ?text },
                ])
            ) {
                keep(request, at, text);
            }
        }
    }
    let mut pending = Vec::new();
    for (request, (requested_at, text)) in requests {
        // It plays here only if here is its one place. A merge can give a
        // request a second channel, a second room, or one of each; it is
        // then withheld from every place it names, and named.
        let mut channels: Vec<Id> = Vec::new();
        for channel in find!(
            channel: Id,
            pattern!(facts, [{ request @ discord::channel: ?channel }])
        ) {
            if !channels.contains(&channel) {
                channels.push(channel);
            }
        }
        let mut rooms: Vec<TextHandle> = Vec::new();
        for room in find!(
            room: TextHandle,
            pattern!(facts, [{ request @ discord::say_place: ?room }])
        ) {
            if !rooms.contains(&room) {
                rooms.push(room);
            }
        }
        if channels.len() + rooms.len() != 1 {
            eprintln!(
                "[discord] say request {request:X} names {} voice channels and {} rooms; \
                 withheld from all of them",
                channels.len(),
                rooms.len()
            );
            continue;
        }
        let settled = [discord::kind_say_played, discord::kind_say_failed]
            .into_iter()
            .any(|settles| {
                exists!(pattern!(facts, [{
                    _?outcome @
                    metadata::tag: settles,
                    discord::say_request: request,
                }]))
            });
        if settled {
            continue;
        }
        let text = match read_text(reader, text, "say request words") {
            Ok(text) => text,
            Err(error) => {
                eprintln!("[discord] say request {request:X} passed over: {error:#}");
                continue;
            }
        };
        let started_at = find!(
            at: Inline<NsTAIInterval>,
            pattern!(facts, [{
                _?outcome @
                metadata::tag: discord::kind_say_started,
                discord::say_request: request,
                metadata::created_at: ?at,
            }])
        )
        .max_by_key(|at| interval_key(*at));
        let direction = find!(
            direction: TextHandle,
            pattern!(facts, [{ request @ discord::speech_direction: ?direction }])
        )
        .next()
        .map(|handle| read_text(reader, handle, "say request direction"))
        .transpose()?;
        let cfg_scale = find!(
            scale: f64,
            pattern!(facts, [{ request @ discord::speech_cfg_scale: ?scale }])
        )
        .next()
        .map(|scale| scale as f32);
        let clear_direction = exists!(pattern!(facts, [{
            request @ metadata::tag: discord::kind_say_clear_direction,
        }]));
        pending.push(PendingSay {
            request,
            requested_at,
            text,
            options: crate::voice::options::SpeechOptions {
                direction,
                clear_direction,
                cfg_scale,
            },
            started_at,
        });
    }
    pending.sort_by_key(|say| (interval_key(say.requested_at), say.request));
    Ok(pending)
}

/// What a speaker that started at `speaker_started` does with an unsettled
/// request: play it, or fail it for the reason given and never play it.
///
/// A request a speaker began before this one started (a crash, or a restart
/// between playing it and recording how it went) may have been heard, so it
/// is failed rather than replayed; one asked for more than [`SAY_STALE`]
/// before this speaker started is failed as stale. Everything else plays,
/// including a request this same speaker began and lost the voice
/// connection on.
pub fn say_turn(say: &PendingSay, speaker_started: Inline<NsTAIInterval>) -> Option<String> {
    let started = interval_key(speaker_started);
    if let Some(began) = say
        .started_at
        .filter(|began| interval_key(*began) < started)
    {
        return Some(format!(
            "a previous speaker began playing it at {} and never recorded how it went; it may \
             have played, so it is not played again",
            moment_label(began)
        ));
    }
    let stale = i128::try_from(SAY_STALE.as_nanos()).expect("the stale bound fits");
    if interval_key(say.requested_at) < started - stale {
        return Some(format!(
            "stale at startup: requested at {}, more than {} s before the speaker started at {}",
            moment_label(say.requested_at),
            SAY_STALE.as_secs(),
            moment_label(speaker_started)
        ));
    }
    None
}

/// An instant as a point interval, the way `metadata::created_at` holds one.
pub fn moment(epoch: Epoch) -> Inline<NsTAIInterval> {
    (epoch, epoch)
        .try_to_inline()
        .expect("point interval encodes")
}

fn moment_label(at: Inline<NsTAIInterval>) -> String {
    let (lower, _): (Epoch, Epoch) = at.try_from_inline().expect("valid TAI interval");
    format!("{lower}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_is_an_open_world_opaque_revision_frontier() {
        let first = ufoid();
        let next = ufoid();
        let secret = ufoid();
        // Authorship can use any id. Metadata annotations and split fact
        // arrival do not change the meaning of an exact reference.
        let mut facts = entity! { &first @
            metadata::tag: discord::kind_auth,
            discord::auth_secret_version: secret.id,
            metadata::name: "an annotation".to_owned(),
        };
        assert_eq!(auth_status(facts.facts()).selected().unwrap(), secret.id);
        facts += entity! { &next @
            metadata::tag: discord::kind_auth,
            metadata::supersedes: first.id,
        };
        assert!(auth_status(facts.facts()).selected().is_err());
        facts += entity! { &next @ discord::auth_secret_version: secret.id };
        assert_eq!(auth_status(facts.facts()).selected().unwrap(), secret.id);
        let alternative = ufoid();
        facts += entity! { &next @ discord::auth_secret_version: alternative.id };
        let status = auth_status(facts.facts());
        assert_eq!(
            status.secret_versions,
            BTreeSet::from([secret.id, alternative.id])
        );
        assert!(status.selected().is_err());
    }

    /// A channel is heard from the very moment a message's own timestamp
    /// names, so a reader comparing the two needs no message id: the live
    /// floor of 2026-09-26 (the end of 20:41:13.190) lets in 20:41:13.191 on,
    /// and a DM channel's floor, one below the message that began it, lets
    /// that message in and nothing sent before its millisecond.
    #[test]
    fn a_channel_is_heard_from_the_millisecond_its_floor_lets_in() {
        let at = |timestamp: &str| interval_key(operations::parse_iso8601(timestamp).unwrap());
        let floor = 1553506755164504063;
        assert_eq!(
            interval_key(heard_from(floor)),
            at("2026-09-26T20:41:13.191000+00:00")
        );
        assert!(at("2026-09-26T20:41:13.190000+00:00") < interval_key(heard_from(floor)));
        let first = 1553079976620851252;
        assert_eq!(
            interval_key(heard_from(first - 1)),
            at("2026-09-25T16:25:21.257000+00:00"),
            "the message's own timestamp"
        );
    }

    /// Something said in a voice channel has no Discord message id: a
    /// reader that checks message ids passes its anchor over instead of
    /// refusing the collection, and a reader of messages finds it with its
    /// transcript as content, its audio beside it.
    #[test]
    fn an_utterance_anchor_without_a_message_id_is_passed_over() {
        let start = heard_from(1553506755164504063);
        let fragment = utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            start,
            "hello there",
            Some(b"RIFF and the rest".to_vec()),
            None,
        )
        .unwrap();
        let mut staged = fragment.clone();
        let reader = staged
            .blobs_mut()
            .snapshot()
            .expect("MemoryBlobStore reader creation is infallible");

        let selected = select_messages(fragment.facts(), None, None).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].created_at, start);
        assert_eq!(
            read_text(&reader, selected[0].content, "content").unwrap(),
            "hello there"
        );
        let anchor = selected[0].anchor;
        assert!(exists!(pattern!(fragment.facts(), [{
            anchor @ metadata::tag: discord::kind_utterance,
        }])));
        let audio: Vec<_> = find!(
            audio: Inline<Handle<RawBytes>>,
            pattern!(fragment.facts(), [{
                _?observation @
                discord::message: anchor,
                discord::utterance_audio: ?audio,
            }])
        )
        .collect();
        let wav: anybytes::Bytes = reader.get(audio[0]).unwrap();
        assert_eq!(&wav[..], b"RIFF and the rest");
    }

    /// One observation carrying two edited timestamps, two reply targets and
    /// two contents is something somebody asserted, not a broken collection:
    /// the read shows every attributed alternative instead of refusing every
    /// channel because of one record.
    #[test]
    fn an_observation_with_several_values_is_shown_not_refused() {
        let floor = 1553506755164504063_u64;
        let start = heard_from(floor);
        let mut fragment = utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            start,
            "hello there",
            None,
            None,
        )
        .unwrap();
        let observation = select_messages(fragment.facts(), None, None).unwrap()[0].observation;
        let first_edit = heard_from(floor + (1_000 << 22));
        let second_edit = heard_from(floor + (2_000 << 22));
        let first_reply = Id::new([1; 16]).unwrap();
        let second_reply = Id::new([2; 16]).unwrap();
        fragment += entity! { ExclusiveId::force_ref(&observation) @
            archive::edited_at: first_edit,
            archive::reply_to: first_reply,
        };
        fragment += entity! { ExclusiveId::force_ref(&observation) @
            archive::edited_at: second_edit,
            archive::reply_to: second_reply,
            archive::content: "hello again",
        };

        let selected = select_messages(fragment.facts(), None, None).unwrap();
        // The two required projections are two shown alternatives of one
        // message, never one picked silently.
        assert_eq!(selected.len(), 2);
        assert!(selected.iter().all(|row| row.observation == observation));
        assert!(selected.iter().all(|row| row.variant_count == 2));
        let mut staged = fragment.clone();
        let reader = staged
            .blobs_mut()
            .snapshot()
            .expect("MemoryBlobStore reader creation is infallible");
        let contents: BTreeSet<String> = selected
            .iter()
            .map(|row| read_text(&reader, row.content, "content").unwrap())
            .collect();
        assert_eq!(
            contents,
            BTreeSet::from(["hello there".to_owned(), "hello again".to_owned()])
        );
        // Edits and reply targets belong to the observation: each shown
        // alternative carries all of them, none paired with one content.
        for row in &selected {
            assert_eq!(row.edited_at, BTreeSet::from([first_edit, second_edit]));
            assert_eq!(row.reply_to, BTreeSet::from([first_reply, second_reply]));
        }
    }

    /// An observation whose creation time a second writer gave another value
    /// has two projections, and the newer one does not hide the older: the
    /// latest-version rule chooses among observations of a message, never
    /// among the alternatives one observation carries.
    #[test]
    fn two_creation_times_of_one_observation_are_both_shown() {
        let floor = 1553506755164504063_u64;
        let mut fragment = utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            heard_from(floor),
            "hello there",
            None,
            None,
        )
        .unwrap();
        let observation = select_messages(fragment.facts(), None, None).unwrap()[0].observation;
        let later = heard_from(floor + (5_000 << 22));
        fragment += entity! { ExclusiveId::force_ref(&observation) @
            metadata::created_at: later,
        };
        let selected = select_messages(fragment.facts(), None, None).unwrap();
        assert_eq!(selected.len(), 2, "{selected:?}");
        assert!(selected.iter().all(|row| row.variant_count == 2));
        assert_eq!(
            selected
                .iter()
                .map(|row| row.created_at)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([heard_from(floor), later])
        );
    }

    /// Two external ids on one user or channel anchor, and a profile naming
    /// an anchor nobody typed, are shown as what they are; labelling the
    /// rest of the collection does not stop at them.
    #[test]
    fn labels_show_every_external_id_and_untyped_profiles() {
        let mut fragment = user_fragment("100000000000000400").unwrap();
        let user = fragment.root().unwrap();
        fragment += entity! { ExclusiveId::force_ref(&user) @
            discord::user_id: "100000000000000401".to_owned(),
        };
        let channel_fragment = channel_fragment("100000000000000201").unwrap();
        let channel = channel_fragment.root().unwrap();
        fragment += channel_fragment;
        fragment += entity! { ExclusiveId::force_ref(&channel) @
            discord::channel_id: "100000000000000202".to_owned(),
        };
        let untyped = Id::new([3; 16]).unwrap();
        fragment += entity! { _ @
            metadata::tag: discord::kind_user_profile,
            discord::user: untyped,
            archive::author_name: "ghost".to_owned(),
        };
        let mut staged = fragment.clone();
        let reader = staged
            .blobs_mut()
            .snapshot()
            .expect("MemoryBlobStore reader creation is infallible");

        let users = user_labels(fragment.facts(), &reader).unwrap();
        assert_eq!(
            users.get(&user).map(String::as_str),
            Some("100000000000000400 / 100000000000000401")
        );
        assert_eq!(users.get(&untyped).map(String::as_str), Some("ghost"));
        let channels = channel_labels(fragment.facts(), &reader).unwrap();
        assert_eq!(
            channels.get(&channel).map(String::as_str),
            Some("100000000000000201 / 100000000000000202")
        );
    }

    /// A voice message heard: its transcript is a message of its author with
    /// the stored recording as its attachment, and no audio stored again.
    #[test]
    fn an_utterance_heard_from_an_attachment_links_it_and_stores_no_audio() {
        let start = heard_from(1553506755164504063);
        let recording = Id::new([7; 16]).unwrap();
        let fragment = utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            start,
            "so happy",
            None,
            Some(recording),
        )
        .unwrap();
        let selected = select_messages(fragment.facts(), None, None).unwrap();
        assert_eq!(selected.len(), 1);
        let anchor = selected[0].anchor;
        let attachments: Vec<Id> = find!(
            attachment: Id,
            pattern!(fragment.facts(), [{
                _?observation @
                discord::message: anchor,
                archive::attachment: ?attachment,
            }])
        )
        .collect();
        assert_eq!(attachments, [recording]);
        assert!(!exists!(pattern!(fragment.facts(), [{
            _?observation @ discord::utterance_audio: _?audio,
        }])));
    }

    #[test]
    fn disconnected_intervals_do_not_advance_the_frontier() {
        let intervals = [
            CoverageInterval::new(100, 150, true).unwrap(),
            CoverageInterval::new(200, 250, false).unwrap(),
        ];
        assert_eq!(
            connected_frontier(&intervals),
            Some(CoverageFrontier {
                floor_exclusive: 100,
                through_inclusive: 150,
            })
        );

        let equal_floor = [
            intervals[0],
            intervals[1],
            CoverageInterval::new(100, 175, true).unwrap(),
        ];
        assert_eq!(
            connected_frontier(&equal_floor),
            Some(CoverageFrontier {
                floor_exclusive: 100,
                through_inclusive: 175,
            })
        );

        let connected = [
            intervals[0],
            intervals[1],
            CoverageInterval::new(150, 220, false).unwrap(),
        ];
        assert_eq!(
            connected_frontier(&connected).unwrap().through_inclusive,
            250
        );

        let mut facts = channel_fragment("100000000000000001").unwrap();
        let channel = facts.root().expect("channel has one root");
        facts += coverage_fragment(channel, intervals[0]);
        facts += coverage_fragment(channel, intervals[1]);
        assert_eq!(
            channel_coverage(facts.facts(), channel).unwrap(),
            Some(CoverageFrontier {
                floor_exclusive: 100,
                through_inclusive: 150,
            })
        );

        // A racing fresh importer cannot redefine the established lower scope
        // boundary by publishing a disconnected later baseline.
        let concurrent_baseline = CoverageInterval::new(300, 350, true).unwrap();
        facts += coverage_fragment(channel, concurrent_baseline);
        assert_eq!(
            channel_coverage(facts.facts(), channel)
                .unwrap()
                .unwrap()
                .through_inclusive,
            150
        );

        // Only explicit connected evidence may bridge to that later interval.
        facts += coverage_fragment(channel, CoverageInterval::new(150, 320, false).unwrap());
        assert_eq!(
            channel_coverage(facts.facts(), channel)
                .unwrap()
                .unwrap()
                .through_inclusive,
            350
        );
    }

    #[test]
    fn late_older_baseline_expands_scope_until_a_bridge_heals_it() {
        let mut facts = channel_fragment("100000000000000002").unwrap();
        let channel = facts.root().expect("channel has one root");

        facts += coverage_fragment(channel, CoverageInterval::new(300, 350, true).unwrap());
        assert_eq!(
            channel_coverage(facts.facts(), channel).unwrap(),
            Some(CoverageFrontier {
                floor_exclusive: 300,
                through_inclusive: 350,
            })
        );

        // A delayed importer proves an older baseline. The union only grew,
        // but continuous coverage now owes the larger (100, ...] scope.
        facts += coverage_fragment(channel, CoverageInterval::new(100, 150, true).unwrap());
        assert_eq!(
            channel_coverage(facts.facts(), channel).unwrap(),
            Some(CoverageFrontier {
                floor_exclusive: 100,
                through_inclusive: 150,
            })
        );

        facts += coverage_fragment(channel, CoverageInterval::new(150, 320, false).unwrap());
        assert_eq!(
            channel_coverage(facts.facts(), channel).unwrap(),
            Some(CoverageFrontier {
                floor_exclusive: 100,
                through_inclusive: 350,
            })
        );
    }

    /// A say request records what (an Archive text fact, out), where (the
    /// voice channel and guild), when and who asked, and its delivery; an
    /// outcome links it and never changes it.
    #[test]
    fn a_say_request_carries_its_words_place_asker_and_delivery() {
        use crate::schemas::blockdag::content_fact;
        let at = moment(Epoch::from_unix_seconds(1_800_000_000.0));
        let options = crate::voice::options::SpeechOptions {
            clear_direction: true,
            cfg_scale: Some(1.0),
            ..Default::default()
        };
        let channel = |channel: &str| SayPlace::Channel {
            guild: None,
            channel: channel.to_owned(),
        };
        let (fragment, request) = say_request_fragment(
            &SayPlace::Channel {
                guild: Some("300".to_owned()),
                channel: "201".to_owned(),
            },
            "Hello there.",
            &options,
            Some("ada"),
            at,
        )
        .unwrap();
        let facts = fragment.facts();
        let words = find!(
            words: Id,
            pattern!(facts, [{ request @ discord::says: ?words }])
        )
        .collect::<Vec<_>>();
        assert_eq!(words.len(), 1);
        let words = words[0];
        assert!(exists!(pattern!(facts, [{
            words @
            metadata::tag: content_fact::KIND,
            content_fact::modality: content_fact::modality::TEXT,
            content_fact::direction: content_fact::direction::OUT,
        }])));
        assert!(exists!(pattern!(facts, [
            { _?channel @ discord::channel_id: "201".to_owned().to_blob().get_handle() },
            { _?guild @ discord::guild_id: "300".to_owned().to_blob().get_handle() },
            {
                request @
                metadata::tag: discord::kind_say_request,
                metadata::tag: discord::kind_say_clear_direction,
                discord::channel: _?channel,
                discord::guild: _?guild,
                archive::author_name: "ada".to_owned().to_blob().get_handle(),
                metadata::created_at: at,
            },
        ])));
        let mut reader = fragment.clone();
        let reader = reader.blobs_mut().snapshot().unwrap();
        let pending = unsettled_say_requests(facts, &reader, &channel("201")).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].text, "Hello there.");
        assert_eq!(pending[0].options, options);
        assert!(unsettled_say_requests(facts, &reader, &channel("202"))
            .unwrap()
            .is_empty());

        // An abort settles it as failed; a completed track as played.
        let mut settled = fragment.clone();
        settled += say_outcome_fragment(request, SayOutcome::Failed("aborted"), at);
        assert!(
            unsettled_say_requests(settled.facts(), &reader, &channel("201"))
                .unwrap()
                .is_empty()
        );
        let mut played = fragment.clone();
        played += say_outcome_fragment(request, SayOutcome::Played, at);
        assert!(
            unsettled_say_requests(played.facts(), &reader, &channel("201"))
                .unwrap()
                .is_empty()
        );
        // Started alone settles nothing.
        let mut started = fragment.clone();
        started += say_outcome_fragment(request, SayOutcome::Started, at);
        let pending = unsettled_say_requests(started.facts(), &reader, &channel("201")).unwrap();
        assert_eq!(pending[0].started_at, Some(at));
    }

    /// A say request is for exactly one place. One for a room carries no
    /// channel, a room that is not a plain name is refused, and a request that
    /// names both (only a merge of two writers can make one) is withheld from
    /// both places' speakers.
    #[test]
    fn a_say_request_is_for_exactly_one_place() {
        let at = moment(Epoch::from_unix_seconds(1_800_000_000.0));
        let options = crate::voice::options::SpeechOptions::default();
        let room = SayPlace::Room("living-room".to_owned());
        let channel = SayPlace::Channel {
            guild: None,
            channel: "201".to_owned(),
        };
        assert!(say_request_fragment(
            &SayPlace::Room("the living room".to_owned()),
            "Hello.",
            &options,
            None,
            at
        )
        .is_err());

        let (in_room, request) = say_request_fragment(&room, "Hello.", &options, None, at).unwrap();
        assert!(!exists!(
            pattern!(in_room.facts(), [{ request @ discord::channel: _?channel }])
        ));
        let mut reader = in_room.clone();
        let reader = reader.blobs_mut().snapshot().unwrap();
        let pending = unsettled_say_requests(in_room.facts(), &reader, &room).unwrap();
        assert_eq!(pending.len(), 1);
        assert!(unsettled_say_requests(in_room.facts(), &reader, &channel)
            .unwrap()
            .is_empty());

        // A repeated identical place is still one place.
        let mut repeated = in_room.clone();
        repeated += entity! { ExclusiveId::force_ref(&request) @
            discord::say_place: "living-room",
        };
        let mut reader = repeated.clone();
        let reader = reader.blobs_mut().snapshot().unwrap();
        assert_eq!(
            unsettled_say_requests(repeated.facts(), &reader, &room)
                .unwrap()
                .len(),
            1
        );

        // Another writer adds a second room: withheld from both rooms.
        let studio = SayPlace::Room("studio".to_owned());
        let mut two_rooms = in_room.clone();
        two_rooms += entity! { ExclusiveId::force_ref(&request) @
            discord::say_place: "studio",
        };
        let mut reader = two_rooms.clone();
        let reader = reader.blobs_mut().snapshot().unwrap();
        for place in [&room, &studio] {
            assert!(unsettled_say_requests(two_rooms.facts(), &reader, place)
                .unwrap()
                .is_empty());
        }

        // Two voice channels on one request: withheld from both.
        let (in_channel, said) =
            say_request_fragment(&channel, "Hello.", &options, None, at).unwrap();
        let mut two_channels = in_channel.clone();
        two_channels += channel_fragment("202").unwrap();
        let other = channel_fragment("202").unwrap().root().unwrap();
        two_channels += entity! { ExclusiveId::force_ref(&said) @ discord::channel: other };
        let mut reader = two_channels.clone();
        let reader = reader.blobs_mut().snapshot().unwrap();
        for place in [&channel, &SayPlace::channel("202")] {
            assert!(unsettled_say_requests(two_channels.facts(), &reader, place)
                .unwrap()
                .is_empty());
        }

        // Another writer adds the channel to the same request.
        let mut merged = in_room.clone();
        merged += channel_fragment("201").unwrap();
        let channel_anchor = channel_fragment("201").unwrap().root().unwrap();
        merged += entity! { ExclusiveId::force_ref(&request) @
            discord::channel: channel_anchor,
        };
        let mut reader = merged.clone();
        let reader = reader.blobs_mut().snapshot().unwrap();
        assert!(unsettled_say_requests(merged.facts(), &reader, &room)
            .unwrap()
            .is_empty());
        assert!(unsettled_say_requests(merged.facts(), &reader, &channel)
            .unwrap()
            .is_empty());
    }
}
