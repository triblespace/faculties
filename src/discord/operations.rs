//! Discord observation faculty.
//!
//! The faculty stores complete, immutable message observations in one
//! SimpleArchive-union collection. Discord snowflakes identify stable anchors;
//! mutable payloads never accumulate conflicting values on those anchors.
//! Replaying an identical REST payload converges on the same intrinsic
//! observation, while an edit creates a new observation linked to the same
//! message anchor.
//!
//! Forward progress is represented by immutable numeric intervals. The first
//! bounded import establishes an explicit baseline immediately before its
//! oldest returned message, or at a floor its caller names. Later reads page
//! forward from the connected frontier, a bounded number of pages per pull,
//! before publishing one interval in the same signed COMMIT as every message
//! and attachment it covers. A bounded recent-window fetch also reconciles
//! edits. The REST API cannot prove deletions or edits outside that window;
//! future Gateway tombstones can be modeled as another immutable observation
//! kind.
//!
//! An attachment is stored with its bytes, and one Discord declares larger
//! than [`MAX_ATTACHMENT_BYTES`] by its name and size alone, so a single
//! oversized file can never hold a channel's ingestion back. The limit is
//! above Discord's own largest upload (500 MB), so in practice every
//! attachment arrives whole. A download is read into memory in full before
//! it is staged, so one pull may briefly hold up to the limit (512 MiB) per
//! attachment; that is acceptable on the hosts we run intake on.
//!
//! A system notice (a pin, a member joining) is stored like any message and
//! marked as one.
//!
//! Bot authentication revisions name exact encrypted Secrets versions. Native
//! operations resolve them with the same store and signing identity as the
//! Discord collection; plaintext is never published in the Discord dataset.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use anybytes::Bytes;
use anyhow::{anyhow, bail, ensure, Context, Result};
#[cfg(test)]
use ed25519_dalek::SigningKey;
use hifitime::{Epoch, TimeScale};
use reqwest::blocking::Client;
use serde_json::{json, Value as JsonValue};
use zeroize::Zeroizing;

use crate::discord as discord_model;
use crate::files as file_capability;
use crate::schemas::archive::archive;
use crate::schemas::discord::{discord, DEFAULT_SCOPE_ID};
use crate::schemas::files::file;
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot, FacultyStore};
use crate::storage::{Author, Authored, Commit};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::encodings::succinctarchive::Rank9AcceleratedSuccinctArchiveBlob;
use triblespace::core::collection::{Collection, CollectionStoreExt, Support};
use triblespace::core::metadata;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::blobencodings::RawBytes;
use triblespace::prelude::inlineencodings::NsTAIInterval;
use triblespace::prelude::*;

const DISCORD_API_BASE: &str = "https://discord.com/api/v10";
/// Attachments Discord declares larger than this are recorded by name and
/// size, without their bytes. It sits above Discord's largest upload (500 MB
/// on the highest Nitro tier), so the name-and-size path is for a declared
/// size no upload should have; the fetch is still bounded by it.
pub const MAX_ATTACHMENT_BYTES: u64 = 512 * 1024 * 1024;
/// How long one attachment download may take, body included: enough for the
/// limit above at under 1 MB/s.
const ATTACHMENT_TIMEOUT: Duration = Duration::from_secs(600);
/// Forward pages one pull reads at most; a longer gap is closed by the pulls
/// after it, each going on from the frontier the one before proved.
const FORWARD_PAGES: usize = 10;
/// Message types somebody writes: default, reply, and the two kinds of
/// application command. Every other type is a system notice.
const WRITTEN_MESSAGE_TYPES: [u64; 4] = [0, 19, 20, 23];

/// Bounded upload budget, including all files in one message. This leaves
/// room for multipart framing under Discord's 25 MiB request limit.
pub const MAX_SEND_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_SEND_ATTACHMENTS: usize = 10;

/// Caller-owned upload bytes. Paths and base64 decoding belong to frontends.
#[derive(Clone)]
pub struct SendAttachment {
    pub filename: String,
    pub media_type: String,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for SendAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendAttachment")
            .field("filename", &self.filename)
            .field("media_type", &self.media_type)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// Validate before credentials, collection access, or external side effects.
pub fn validate_send(channel_id: &str, text: &str, attachments: &[SendAttachment]) -> Result<()> {
    discord_model::validate_snowflake(channel_id)?;
    ensure!(
        !text.trim().is_empty() || !attachments.is_empty(),
        "empty message body: provide text or attachments"
    );
    ensure!(
        text.chars().count() <= 2000,
        "message body exceeds 2000 characters"
    );
    ensure!(
        attachments.len() <= MAX_SEND_ATTACHMENTS,
        "at most {MAX_SEND_ATTACHMENTS} attachments per message"
    );
    let mut total = 0usize;
    for attachment in attachments {
        let name = &attachment.filename;
        ensure!(
            !name.trim().is_empty() && name.len() <= 255 && name != "." && name != ".."
                && !name.contains(['/', '\\']) && !name.chars().any(char::is_control),
            "attachment filename must be a leaf name of at most 255 bytes without control characters"
        );
        ensure!(
            attachment.media_type.len() <= 255,
            "attachment media type is too long"
        );
        file_capability::normalize_media_type(&attachment.media_type)?;
        total = total
            .checked_add(attachment.bytes.len())
            .ok_or_else(|| anyhow!("attachment size overflow"))?;
        ensure!(
            total <= MAX_SEND_ATTACHMENT_BYTES,
            "attachments exceed the 20 MiB total upload limit"
        );
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct SendReceipt {
    pub message_id: String,
    pub channel_id: String,
    /// The message the send asked to reply to, if it asked.
    pub requested_reply_to: Option<String>,
    /// What Discord's returned message says it replies to. A reply is stored
    /// with it and a later read shows it; an unreadable relation is stored
    /// as no reply, and said here with its reason.
    pub reply: ReplyRelation,
    pub commit: Commit,
}

/// What one Discord message object says it replies to ([`replied_to`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplyRelation {
    /// It replies to the message Discord names by this id.
    Reply(String),
    /// It is no reply: not of type REPLY, or its reference is no reply's.
    NotReply,
    /// It is a REPLY whose relation cannot be read, for the reason given: no
    /// `message_reference` at all, a malformed one, an invalid or missing
    /// target id, or a `referenced_message` naming another message than the
    /// reference. The message is kept all the same, without a reply target.
    Unreadable(String),
}

impl ReplyRelation {
    /// The target id, for a reply that could be read.
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::Reply(target) => Some(target),
            Self::NotReply | Self::Unreadable(_) => None,
        }
    }
}

/// A message stored without its reply relation because the relation could
/// not be read ([`ReplyRelation::Unreadable`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnreadableReply {
    pub channel_id: String,
    pub message_id: String,
    pub reason: String,
}
#[derive(Clone, Debug)]
pub struct PullOptions {
    pub channel_id: Option<String>,
    pub fetch_limit: u32,
    pub reconcile_limit: u32,
}
impl Default for PullOptions {
    fn default() -> Self {
        Self {
            channel_id: None,
            fetch_limit: 100,
            reconcile_limit: 50,
        }
    }
}
impl PullOptions {
    pub fn validate(&self) -> Result<()> {
        if let Some(channel) = &self.channel_id {
            discord_model::validate_snowflake(channel)?;
        }
        if !(1..=100).contains(&self.fetch_limit) || !(1..=100).contains(&self.reconcile_limit) {
            bail!("fetch_limit and reconcile_limit must each be between 1 and 100");
        }
        Ok(())
    }
}
impl Default for ReadOptions {
    fn default() -> Self {
        Self {
            channel_id: None,
            since: None,
            limit: 20,
            descending: false,
        }
    }
}
impl ReadOptions {
    pub fn validate(&self) -> Result<()> {
        if let Some(channel) = &self.channel_id {
            discord_model::validate_snowflake(channel)?;
        }
        if let Some(since) = &self.since {
            parse_iso8601(since.trim())?;
        }
        Ok(())
    }
}
#[derive(Clone, Debug)]
pub struct ChannelReceipt {
    pub channel_id: String,
    pub observations: usize,
    pub coverage: Option<discord_model::CoverageInterval>,
    pub commit: Option<Commit>,
    /// The forward read stopped at its page budget with more to read: pull
    /// again to go on.
    pub more: bool,
    /// Stored messages whose reply relation could not be read, so they were
    /// stored without it.
    pub unreadable_replies: Vec<UnreadableReply>,
    /// What the pull's view of the collection could not load
    /// ([`crate::storage::unread_foundations_note`]): its coverage, and the
    /// attachment bytes it reuses, are read from the rest, so it may fetch
    /// again what those foundations hold, never lose it.
    pub notes: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct ChannelPull {
    pub channel_id: String,
    pub name: String,
    pub result: std::result::Result<ChannelReceipt, String>,
}
#[derive(Clone, Debug)]
pub struct PullReport {
    pub all_visible: bool,
    pub guilds: usize,
    pub channels: Vec<ChannelPull>,
}
#[derive(Clone, Debug)]
pub struct ObservedMessage {
    pub observation: Id,
    pub anchor: Id,
    pub created_at: Inline<NsTAIInterval>,
    /// Every edit time the observation asserts; ordinarily none or one.
    pub edited_at: BTreeSet<Inline<NsTAIInterval>>,
    pub channel: Id,
    pub channel_name: Option<String>,
    pub author: String,
    pub content: String,
    /// Every reply target the observation asserts; ordinarily none or one.
    pub reply_to: BTreeSet<Id>,
    /// Each of `reply_to` as the store holds it ([`ReplyTarget`]).
    pub replies_to: Vec<ReplyTarget>,
    pub attachments: BTreeSet<Id>,
    /// Each of `attachments` as the store holds it ([`AttachmentView`]).
    pub attached: Vec<AttachmentView>,
    /// The Discord message ids the anchor asserts (ordinarily one; none for
    /// something said in a voice channel or a presence notice): what a send
    /// names to reply to it, and what resolves an attachment back to the
    /// message it came with. Sorted and deduplicated, ready to render.
    pub message_ids: Vec<String>,
    /// Somebody coming into or leaving a voice channel, when the message is
    /// that notice: presented as the event, never as its (empty) content.
    pub presence: Option<discord_model::Presence>,
    /// Open-set voice speaker attribution recorded on this observation, if
    /// voice attribution ran (`Goal c609e223`).
    pub speaker: Option<discord_model::SpeakerAttribution>,
    pub variant_index: usize,
    pub variant_count: usize,
    /// Where this row stands among the alternatives one observation carries
    /// ([`discord_model::SelectedMessageVersion::alternative_index`]).
    pub alternative_index: usize,
    pub alternative_count: usize,
}

/// The message a shown message replies to, as the store holds it: its
/// Discord ids, and who wrote it and how it begins when it is stored here.
/// Read from the stored relations only; a target nothing here observed is
/// shown by its id, never refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplyTarget {
    pub anchor: Id,
    /// The Discord message ids the target's anchor asserts (ordinarily one),
    /// sorted and deduplicated.
    pub message_ids: Vec<String>,
    /// The target's latest stored version (several when observations of it
    /// diverge), each by its author with the start of its text; empty when
    /// no observation of the target is stored here.
    pub quotes: Vec<ReplyQuote>,
}

/// Who wrote a replied-to message and how it begins.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ReplyQuote {
    pub author: String,
    /// At most [`REPLY_SNIPPET_CHARS`] characters of its text, whitespace
    /// runs folded to one space, with "…" when there was more.
    pub snippet: String,
}

/// How much of a replied-to message's text a read shows.
pub const REPLY_SNIPPET_CHARS: usize = 60;

/// One attachment of a shown message, as intake stored it: every name and
/// every stored content it asserts (ordinarily one of each, possibly none),
/// each list sorted and deduplicated, ready to render. Read from the stored
/// relations only; nothing is fetched or guessed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AttachmentView {
    pub attachment: Id,
    pub names: Vec<String>,
    pub contents: Vec<file_capability::ContentHandle>,
}
/// Something one user said in a voice channel: what `discord live` hears,
/// stored as a message in that channel ([`Discord::observe_utterance`]).
///
/// Its Debug output names the channel, the user and the sizes, never the
/// transcript, so that a log line can never carry what was said.
#[derive(Clone, PartialEq)]
pub struct Utterance {
    pub channel: u64,
    pub user: u64,
    /// When it began, in milliseconds since the Unix epoch.
    pub start_ms: u64,
    pub transcript: String,
    /// What was said, as a 16 kHz mono 16-bit PCM WAV; empty when it was
    /// heard from a stored `attachment`.
    pub wav: Vec<u8>,
    /// The stored attachment entity it was heard from (a voice message's
    /// recording), which stands for its audio: none is stored again.
    pub attachment: Option<Id>,
    /// Optional open-set speaker attribution produced during hearing.
    pub speaker: Option<discord_model::SpeakerAttribution>,
}

impl std::fmt::Debug for Utterance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Utterance")
            .field("channel", &self.channel)
            .field("user", &self.user)
            .field("start_ms", &self.start_ms)
            .field("transcript_chars", &self.transcript.chars().count())
            .field("wav_bytes", &self.wav.len())
            .field("attachment", &self.attachment)
            .field("speaker", &self.speaker)
            .finish()
    }
}

impl Utterance {
    /// When it began, as the point interval a message's
    /// `metadata::created_at` is.
    pub fn started(&self) -> Inline<NsTAIInterval> {
        unix_millisecond(self.start_ms)
    }
}

/// A sentence somebody finished in a voice channel while they went on
/// speaking: what `discord live` publishes before the utterance it belongs
/// to closes, stored as a `kind_heard_sentence` record
/// ([`Discord::observe_sentence`]), never as an utterance of its own. The
/// utterance, once it closes, holds the whole transcript and audio.
///
/// Its Debug output, like an [`Utterance`]'s, never carries the text.
#[derive(Clone, PartialEq)]
pub struct Sentence {
    pub channel: u64,
    pub user: u64,
    /// When the utterance it belongs to began, in milliseconds since the
    /// Unix epoch: that utterance's [`Utterance::start_ms`].
    pub start_ms: u64,
    /// When the hearing had heard it finished, in milliseconds since the
    /// Unix epoch: the end of the audio whose transcript showed more words
    /// after it.
    pub heard_ms: u64,
    pub text: String,
    /// Optional open-set speaker attribution observed while speaking.
    pub speaker: Option<discord_model::SpeakerAttribution>,
}

impl std::fmt::Debug for Sentence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sentence")
            .field("channel", &self.channel)
            .field("user", &self.user)
            .field("start_ms", &self.start_ms)
            .field("heard_ms", &self.heard_ms)
            .field("text_chars", &self.text.chars().count())
            .field("speaker", &self.speaker)
            .finish()
    }
}

/// Somebody coming into or leaving a voice channel, as `discord live` sees
/// the members of its own ([`super::presence::Members`]); stored as a system
/// notice there ([`Discord::observe_presence`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresenceChange {
    pub channel: u64,
    pub user: u64,
    /// The user's name as Discord gave it with the change, when it did.
    pub name: Option<String>,
    pub presence: discord_model::Presence,
    /// When it was seen, in milliseconds since the Unix epoch: Discord does
    /// not say when a voice state changed.
    pub seen_ms: u64,
}

impl PresenceChange {
    /// When it was seen, as the point interval a message's
    /// `metadata::created_at` is.
    pub fn seen(&self) -> Inline<NsTAIInterval> {
        unix_millisecond(self.seen_ms)
    }
}

/// A moment in milliseconds since the Unix epoch, as a point interval.
pub(crate) fn unix_millisecond(milliseconds: u64) -> Inline<NsTAIInterval> {
    epoch_interval(Epoch::from_unix_duration(
        hifitime::Unit::Millisecond * milliseconds as i64,
    ))
}

#[derive(Clone, Debug)]
pub struct History {
    pub channel_id: Option<String>,
    pub messages: Vec<ObservedMessage>,
    /// Scope notes for this read: unread foundations
    /// ([`crate::storage::unread_foundations_note`]) and any limit truncation.
    pub notes: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub kind: i64,
}
#[derive(Clone, Debug)]
pub struct GuildChannels {
    pub id: String,
    pub name: String,
    pub channels: Vec<Channel>,
}

#[derive(Clone, Debug)]
pub struct ChannelListing {
    pub bot_in_any_guild: bool,
    pub guilds: Vec<GuildChannels>,
}

/// Direct Discord operations with pile-backed authentication. Resident reads
/// require no credential. Native operations never consult the environment.
#[derive(Clone)]
pub struct Discord {
    storage: crate::storage::Storage,
    token: Option<Zeroizing<String>>,
}
impl std::fmt::Debug for Discord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discord")
            .field("storage", &self.storage)
            .field("token_configured", &self.token.is_some())
            .finish()
    }
}
impl Discord {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            storage,
            token: None,
        }
    }
    /// Explicit credential override for the standalone CLI's existing callers.
    /// MCP and app adapters use the pile-backed resolver instead.
    pub fn with_token(mut self, token: String) -> Self {
        self.token = Some(Zeroizing::new(token));
        self
    }
    fn storage(&self) -> DiscordStorage<'_> {
        DiscordStorage {
            storage: &self.storage,
        }
    }
    /// Metadata only: this does not open a Secrets version.
    pub fn auth_status(&self) -> Result<discord_model::AuthStatus> {
        self.auth_status_read().map(|(status, _)| status)
    }
    /// [`Self::auth_status`] over what this observation could load, with the
    /// foundations it could not: a newer binding among them would be missed,
    /// so a frontend says so beside the status.
    pub fn auth_status_read(&self) -> Result<(discord_model::AuthStatus, Vec<String>)> {
        self.storage().with_session_read(|session| {
            Ok((
                discord_model::auth_status(&session.facts),
                session.view().notes(),
            ))
        })
    }
    /// Bind one exact existing Secrets version, reconciling every observed
    /// authentication head. No credential is imported, delivered or granted.
    pub fn auth_set(&self, secret: Id) -> Result<Id> {
        self.preflight_write()?;
        // Prove that the selected signing identity can open this version.
        // Close the operation before entering the shared store again.
        drop(self.open_token(secret)?);
        self.storage().with_session(|session| {
            let status = discord_model::auth_status(&session.facts);
            if status.selected().ok() == Some(secret) {
                return Ok(*status.heads.first().expect("settled auth head"));
            }
            let fragment = discord_model::auth_fragment(secret, status.heads);
            let revision = fragment.root().expect("authentication revision root");
            session.commit(fragment, "discord: bind exact Secrets version".to_owned())?;
            Ok(revision)
        })
    }
    fn open_token(&self, secret: Id) -> Result<Zeroizing<String>> {
        let bytes = crate::secrets::Secrets::with_storage(self.storage.clone())
            .get(secret)
            .with_context(|| format!("open configured Discord Secrets version {secret:X}"))?;
        let token = std::str::from_utf8(&bytes)
            .map_err(|_| anyhow!("configured Discord credential is not UTF-8"))?
            .trim();
        if token.is_empty() || token.bytes().any(|byte| byte.is_ascii_control()) {
            bail!("configured Discord credential is empty or contains control characters");
        }
        Ok(Zeroizing::new(token.to_owned()))
    }
    /// The token to post with, for a caller that writes (send, pull, live):
    /// a strict session that takes up what has arrived first.
    pub(crate) fn token(&self) -> Result<Zeroizing<String>> {
        self.token_with(true)
    }
    /// The token for a caller that only reads, such as listing channels:
    /// as strict, but it publishes nothing, so it takes nothing up and an
    /// unattached newer binding refuses it.
    fn token_stored(&self) -> Result<Zeroizing<String>> {
        self.token_with(false)
    }
    fn token_with(&self, take_up: bool) -> Result<Zeroizing<String>> {
        if let Some(token) = &self.token {
            if token.trim().is_empty() {
                bail!("empty Discord credential override");
            }
            return Ok(token.clone());
        }
        // Strict: a newer binding held in a foundation that is away would
        // otherwise leave the previous bot's still-valid token selected, and
        // the send would post as that bot. `auth status` reads what is here;
        // choosing whom to post as does not. A writer's strict session takes
        // up what has arrived first, so only a binding that cannot be had
        // refuses it; a reader's takes nothing up.
        fn select(session: &mut DiscordSession<'_>) -> Result<Id> {
            discord_model::auth_status(&session.facts).selected()
        }
        let storage = self.storage();
        let secret = if take_up {
            storage.with_session(select)?
        } else {
            storage.with_session_stored(select)?
        };
        self.open_token(secret)
    }
    /// Post literal text, after proving collection WRITE admission, then persist the returned observation.
    pub fn send(&self, channel_id: &str, text: &str) -> Result<SendReceipt> {
        self.send_attachments(channel_id, text, &[])
    }
    /// [`Self::send_attachments`] as a reply to `reply_to`, when given: the
    /// Discord id of a message stored in this channel (the id `read` shows).
    /// A target not stored there is refused before anything is posted, and
    /// Discord is asked to refuse the reply rather than post it as an
    /// ordinary message should the target be gone upstream. No
    /// `allowed_mentions` is sent, which Discord documents as parsing every
    /// mention type with `replied_user` at its default, false: the target's
    /// author is not mentioned for being replied to ([`AllowedMentions`]).
    pub fn send_reply(
        &self,
        channel_id: &str,
        text: &str,
        attachments: &[SendAttachment],
        reply_to: Option<&str>,
    ) -> Result<SendReceipt> {
        self.send_through(channel_id, text, attachments, None, reply_to, &mut Https)
    }
    /// [`Self::send`] with an explicit mention policy: only what `mentions`
    /// allows can ping, whatever the text contains. Additive: `send` keeps
    /// Discord's default.
    pub fn send_mentioning(
        &self,
        channel_id: &str,
        text: &str,
        mentions: &AllowedMentions,
    ) -> Result<SendReceipt> {
        self.send_through(channel_id, text, &[], Some(mentions), None, &mut Https)
    }
    /// Send text and/or files through the same authentication and observation path.
    /// Never retry automatically: an uncertain response or failed retention can
    /// follow a successful external send.
    pub fn send_attachments(
        &self,
        channel_id: &str,
        text: &str,
        attachments: &[SendAttachment],
    ) -> Result<SendReceipt> {
        self.send_reply(channel_id, text, attachments, None)
    }
    /// The one send path every other send method is: validate, prove
    /// collection WRITE admission, refuse a reply target this channel does not
    /// store, post through `transport`, then store what Discord returned
    /// (downloading its attachment bytes through the same transport) as an
    /// ordinary observation. `mentions` is the message's mention policy, or
    /// Discord's default when `None` ([`AllowedMentions`]).
    ///
    /// Callers outside this module (another faculty posting its own bytes)
    /// pass [`Https`]; tests pass a fake, so no test needs the network and
    /// every caller shares this exact path rather than a second client.
    pub fn send_through(
        &self,
        channel_id: &str,
        text: &str,
        attachments: &[SendAttachment],
        mentions: Option<&AllowedMentions>,
        reply_to: Option<&str>,
        transport: &mut dyn SendTransport,
    ) -> Result<SendReceipt> {
        if let Some(mentions) = mentions {
            mentions.validate()?;
        }
        validate_send(channel_id, text, attachments)?;
        validate_reply_to(reply_to)?;
        self.preflight_write()?;
        // `send_with` posts once and only then downloads, so these two
        // borrows never overlap.
        let transport = std::cell::RefCell::new(transport);
        send_with(
            self.storage(),
            &self.token()?,
            channel_id,
            text,
            attachments,
            reply_to,
            |token, channel, text, attachments, reply_to| {
                transport
                    .borrow_mut()
                    .post(token, channel, text, attachments, mentions, reply_to)
            },
            |url, limit| transport.borrow_mut().attachment(url, limit),
        )
    }
    /// [`Self::send_through`] with a bare post closure and real attachment
    /// downloads, for the tests that predate the transport.
    #[cfg(test)]
    fn send_using(
        &self,
        channel_id: &str,
        text: &str,
        attachments: &[SendAttachment],
        reply_to: Option<&str>,
        post: impl FnOnce(&str, &str, &str, &[SendAttachment], Option<&str>) -> Result<JsonValue>,
    ) -> Result<SendReceipt> {
        struct Once<F>(Option<F>);
        impl<F> SendTransport for Once<F>
        where
            F: FnOnce(&str, &str, &str, &[SendAttachment], Option<&str>) -> Result<JsonValue>,
        {
            fn post(
                &mut self,
                token: &str,
                channel_id: &str,
                text: &str,
                attachments: &[SendAttachment],
                _: Option<&AllowedMentions>,
                reply_to: Option<&str>,
            ) -> Result<JsonValue> {
                (self.0.take().expect("one post per send"))(
                    token,
                    channel_id,
                    text,
                    attachments,
                    reply_to,
                )
            }
            fn attachment(&mut self, url: &str, limit: u64) -> Result<Vec<u8>> {
                fetch_attachment_bytes(url, limit)
            }
        }
        self.send_through(
            channel_id,
            text,
            attachments,
            None,
            reply_to,
            &mut Once(Some(post)),
        )
    }
    /// Observe the resident collection; this never lists guilds, fetches messages, or opens credentials.
    pub fn read(&self, options: ReadOptions) -> Result<History> {
        options.validate()?;
        self.storage()
            .with_session_read(|session| read_history(&session.view(), &options))
    }
    /// Search live Discord messages: ranked BM25 words, or with `literal`
    /// case-insensitive substring matching backed by trigram covers.
    pub fn search(
        &self,
        channel_id: Option<&str>,
        query: &str,
        literal: bool,
        limit: usize,
    ) -> Result<crate::storage::Noted<Vec<super::index::SearchHit>>> {
        self.storage
            .scope(|storage| super::index::search(storage, channel_id, query, literal, limit))
    }
    /// Ranked BM25 word search as one source of universal `search`.
    pub fn search_hits(
        &self,
        query: &str,
    ) -> Result<crate::search::SourceRead<super::index::SearchHit>> {
        self.storage
            .scope(|storage| super::index::search_hits(storage, query))
    }
    /// Register and bring Discord's Word and Trigram BM25 covers up to date.
    pub fn index(&self) -> Result<[usize; 2]> {
        self.storage.scope(super::index::index)
    }
    /// Live Discord messages ranked by meaning to `text` (WeMM), embedded by
    /// the resident `faculties maintain` without loading a model here.
    #[cfg(feature = "wemm")]
    pub fn similar(
        &self,
        channel_id: Option<&str>,
        text: &str,
        limit: usize,
    ) -> Result<crate::storage::Noted<Vec<super::index::SearchHit>>> {
        anyhow::ensure!(!text.trim().is_empty(), "discord similar requires a query");
        let asked =
            crate::wemm::Asked::text(&self.storage, text, crate::wemm::resident::SIMILAR_WAIT)?;
        self.storage.scope(|storage| {
            super::index::similar(
                storage,
                crate::wemm::Scorer::Asked(&asked),
                channel_id,
                text,
                limit,
            )
        })
    }
    #[cfg(not(feature = "wemm"))]
    pub fn similar(
        &self,
        _channel_id: Option<&str>,
        _text: &str,
        _limit: usize,
    ) -> Result<crate::storage::Noted<Vec<super::index::SearchHit>>> {
        anyhow::bail!("discord similar requires the wemm feature")
    }
    /// Derive missing WeMM rows for Discord message bodies (`faculties maintain`).
    #[cfg(feature = "wemm")]
    pub fn derive_wemm(&self, session: &crate::wemm::Session) -> Result<crate::wemm::Derived> {
        self.storage
            .scope(|storage| super::index::derive_wemm(storage, session))
    }
    /// Pull one complete forward interval plus bounded recent edits, optionally for every visible channel.
    /// Per-channel failures in an all-visible pull are retained explicitly in the report.
    pub fn pull(&self, options: PullOptions) -> Result<PullReport> {
        options.validate()?;
        self.preflight_write()?;
        pull(self.storage(), &self.token()?, options)
    }
    /// Pull one channel as [`Self::pull`] does, reading Discord through
    /// `source`. `floor` is the message id intake reads the channel from:
    /// nothing at or below it is stored, on the forward read or the recent
    /// page alike, and the forward read goes on from as far as coverage
    /// reaches from the floor, whatever older coverage the channel has; with
    /// none past the floor it begins just after the floor instead of taking
    /// the newest page as a bounded baseline. With a floor, the channel is
    /// also recorded as heard from there ([`discord_model::intake_fragment`]):
    /// with what the pull stores, or on its own while the collection does
    /// not have it yet, so what `discord read` brings in later that was sent
    /// after the floor is known to be heard although intake stored none of
    /// it.
    pub fn pull_channel(
        &self,
        channel_id: &str,
        floor: Option<u64>,
        source: &mut dyn Source,
    ) -> Result<ChannelReceipt> {
        let options = PullOptions {
            channel_id: Some(channel_id.to_owned()),
            ..PullOptions::default()
        };
        options.validate()?;
        let storage = self.storage();
        storage.storage.scope(|owner| {
            let storage = DiscordStorage { storage: owner };
            let mut view = storage.with_session_read(|session| Ok(session.view()))?;
            pull_channel(
                storage,
                &mut view,
                source,
                channel_id,
                floor,
                options.fetch_limit,
                options.reconcile_limit,
            )
        })
    }
    /// Store one message object as Discord delivered it, over the gateway
    /// (MESSAGE_CREATE, or a complete MESSAGE_UPDATE) or from REST: exactly
    /// the observation a pull stores for the same message, attachments
    /// included, so a replayed event or an overlapping pull converges on it.
    /// Coverage is untouched; only a pull proves an interval complete.
    ///
    /// `floor` is where intake reads the message's channel from, and the
    /// message must be above it: the channel is recorded as heard from there
    /// ([`discord_model::intake_fragment`]) in the same commit, so no reader
    /// ever has a message intake stored without knowing it was heard.
    pub fn observe(
        &self,
        message: JsonValue,
        floor: u64,
        source: &mut dyn Source,
    ) -> Result<Commit> {
        let (mut fragment, message_id, channel_id) =
            message_fragment(message, |url, size| source.attachment(url, size))?;
        ensure!(
            discord_model::validate_snowflake(&message_id)? > floor,
            "Discord message {message_id} is at or below where intake reads channel \
             {channel_id} from ({floor})"
        );
        fragment += discord_model::intake_fragment(&channel_id, floor)?;
        self.storage().publish(
            fragment,
            format!("discord: observed message {message_id} in channel {channel_id}"),
        )
    }
    /// Store something said in a voice channel as a message there, with its
    /// audio ([`discord_model::utterance_fragment`]). `floor` is where intake
    /// hears the channel from: the channel is recorded as heard from there
    /// ([`discord_model::intake_fragment`]) in the same commit, as
    /// [`Self::observe`] records a text channel, so readers take the
    /// utterance for news. The same utterance stored again converges on the
    /// same observation.
    ///
    /// In an exclusive voice period ([`discord_model::exclusive_recipients`]:
    /// one active at any moment from when the utterance began to now) it is
    /// published as notifying the period's recipients only
    /// ([`discord_model::exclusive_utterance_fragment`]).
    pub fn observe_utterance(&self, utterance: &Utterance, floor: u64) -> Result<Commit> {
        let channel = utterance.channel.to_string();
        let anchor = discord_model::utterance_id(
            &channel,
            &utterance.user.to_string(),
            utterance.started(),
        )?;
        let exclusive = self.line_audience(&channel, Some(anchor), utterance.started())?;
        self.storage().publish_as(
            |author| {
                let mut fragment = discord_model::utterance_line_fragment_with_speaker(
                    &channel,
                    &utterance.user.to_string(),
                    utterance.started(),
                    &utterance.transcript,
                    (!utterance.wav.is_empty()).then(|| utterance.wav.clone()),
                    utterance.attachment,
                    exclusive.as_ref(),
                    Some(publisher(author)),
                    utterance.speaker.as_ref(),
                )?;
                fragment += discord_model::intake_fragment(&channel, floor)?;
                Ok(fragment)
            },
            format!(
                "discord: heard user {} in voice channel {channel} at {}",
                utterance.user,
                format_interval(utterance.started())
            ),
        )
    }
    /// The attachment entity this pile holds for a Discord attachment, by
    /// Discord's attachment id and its file name, as a stored message names
    /// it, with its bytes; None when no bytes are held (one too large to
    /// store, say).
    pub fn attachment_bytes(&self, source_id: &str, filename: &str) -> Result<Option<(Id, Bytes)>> {
        let source: discord_model::TextHandle = source_id.to_owned().to_blob().get_handle();
        let name: discord_model::TextHandle =
            file_capability::leaf_name(filename).to_blob().get_handle();
        self.storage().with_session_read(|session| {
            let found = find!(
                (attachment: Id, content: file_capability::ContentHandle),
                pattern!(&session.facts, [
                    {
                        ?attachment @
                        metadata::tag: archive::kind_attachment,
                        archive::attachment_source_id: &source,
                        archive::attachment_name: &name,
                        archive::attachment_file: _?file,
                    },
                    { _?file @ file::content: ?content },
                ])
            )
            .find_map(|(attachment, content)| {
                let bytes = session.reader.get::<Bytes, RawBytes>(content).ok()?;
                Some((attachment, bytes))
            });
            // Bytes found are the answer. None found while a foundation
            // could not be loaded is not "none held": they may be there.
            if found.is_none() && !session.unread.is_empty() {
                return Err(crate::storage::IncompleteAttachedRead {
                    unread: session.unread.clone(),
                }
                .into());
            }
            Ok(found)
        })
    }
    /// Store a sentence somebody finished in a voice channel while they went
    /// on speaking ([`discord_model::sentence_fragment`]), with where intake
    /// hears the channel from, as [`Self::observe_utterance`] does.
    /// In an exclusive voice period covering the utterance from its
    /// beginning to now it is published as exclusive, as the utterance will
    /// be.
    pub fn observe_sentence(&self, sentence: &Sentence, floor: u64) -> Result<Commit> {
        let channel = sentence.channel.to_string();
        let start = unix_millisecond(sentence.start_ms);
        let heard = unix_millisecond(sentence.heard_ms);
        let user = sentence.user.to_string();
        let anchor = discord_model::utterance_id(&channel, &user, start)?;
        let exclusive = self.line_audience(&channel, Some(anchor), start)?;
        self.storage().publish_as(
            |author| {
                let mut fragment = discord_model::sentence_line_fragment_with_speaker(
                    &channel,
                    &user,
                    start,
                    heard,
                    &sentence.text,
                    exclusive.as_ref(),
                    Some(publisher(author)),
                    sentence.speaker.as_ref(),
                )?;
                fragment += discord_model::intake_fragment(&channel, floor)?;
                Ok(fragment)
            },
            format!(
                "discord: heard user {} finish a sentence in voice channel {channel} at {}",
                sentence.user,
                format_interval(unix_millisecond(sentence.heard_ms))
            ),
        )
    }
    /// Store somebody coming into or leaving a voice channel as a system
    /// notice there ([`discord_model::presence_fragment`]). `floor` is where
    /// intake hears the channel from, recorded in the same commit as
    /// [`Self::observe_utterance`] records it, so readers take the notice for
    /// news. The same change stored again converges on the same notice. In
    /// an exclusive voice period it notifies the period's recipients only.
    pub fn observe_presence(&self, change: &PresenceChange, floor: u64) -> Result<Commit> {
        let channel = change.channel.to_string();
        let exclusive = self.line_audience(&channel, None, change.seen())?;
        let user = change.user.to_string();
        self.storage().publish_as(
            |author| {
                let mut fragment = discord_model::presence_line_fragment(
                    &channel,
                    &user,
                    change.name.as_deref(),
                    change.presence,
                    change.seen(),
                    exclusive.as_ref(),
                    Some(publisher(author)),
                )?;
                fragment += discord_model::intake_fragment(&channel, floor)?;
                Ok(fragment)
            },
            format!(
                "discord: user {} {} voice channel {channel} at {}",
                change.user,
                change.presence.verb(),
                format_interval(change.seen())
            ),
        )
    }
    /// Whom a line in `channel` from `from` to now notifies
    /// ([`discord_model::line_audience`]), by what this process can read
    /// now: None when it is shared, an empty audience when it is withheld.
    /// A request that has not reached this pile, or that no publisher has
    /// applied, changes nothing here; a read that could not load every
    /// foundation withholds the line rather than share it.
    fn line_audience(
        &self,
        channel: &str,
        anchor: Option<Id>,
        from: Inline<NsTAIInterval>,
    ) -> Result<Option<discord_model::ExclusiveRecipients>> {
        let now = crate::clock::tai_nanoseconds_now()?;
        let from = discord_model::interval_key(from);
        self.storage().with_session_read(|session| {
            Ok(discord_model::line_audience(
                &session.facts,
                channel,
                anchor,
                from,
                now,
                session.unread.is_empty(),
            ))
        })
    }
    /// Apply the next exclusive voice period of `channel`
    /// ([`discord_model::exclusive_period_to_apply`]) as the `discord live`
    /// whose bot is the user `publisher`: recorded
    /// ([`discord_model::exclusive_applied_fragment`]) the first time this
    /// publisher reads the request, from which moment it publishes lines in
    /// the channel for the period's recipients. One applied period stands in
    /// a channel at a time. Refused, applying nothing, when the collection
    /// cannot be read whole. The period applied, if any.
    pub fn apply_exclusive_voice(&self, channel: &str, publisher: &str) -> Result<Option<Id>> {
        discord_model::validate_snowflake(publisher).context("the publisher's bot user id")?;
        self.storage().with_session(|session| {
            let writer = self::publisher(session.writer.author());
            let now = crate::clock::now()?;
            let key = now.to_tai_duration().total_nanoseconds();
            let Some(period) =
                discord_model::exclusive_period_to_apply(&session.facts, channel, key)
            else {
                return Ok(None);
            };
            let (fragment, _) =
                discord_model::exclusive_applied_fragment(period, publisher, writer, now)?;
            session.commit(
                fragment,
                format!("discord: applied exclusive voice period {period:X} in channel {channel}"),
            )?;
            Ok(Some(period))
        })
    }
    /// Record the Discord user a bot token of this pile authenticates as, so
    /// readers can tell the pile's own messages from everyone else's.
    pub fn record_bot_account(&self, user_id: &str) -> Result<Commit> {
        self.storage().publish(
            discord_model::bot_account_fragment(user_id)?,
            format!("discord: bot account is user {user_id}"),
        )
    }
    /// Publish a request that `text` be spoken at `place`, a Discord voice
    /// channel or a room ([`discord_model::say_request_fragment`]), asked now
    /// by `persona`, and return the request's id.
    pub fn request_speech(
        &self,
        place: &discord_model::SayPlace,
        text: &str,
        options: &crate::voice::options::SpeechOptions,
        persona: Option<&str>,
    ) -> Result<Id> {
        let (fragment, request) = discord_model::say_request_fragment(
            place,
            text,
            options,
            persona,
            discord_model::moment(crate::clock::now()?),
        )?;
        self.storage().publish(
            fragment,
            format!("discord: say request {request:X} in {place}"),
        )?;
        Ok(request)
    }
    /// The say requests for `place` no outcome has settled, oldest first
    /// ([`discord_model::unsettled_say_requests`]).
    pub fn unsettled_speech(
        &self,
        place: &discord_model::SayPlace,
    ) -> Result<Vec<discord_model::PendingSay>> {
        self.storage().with_session(|session| {
            discord_model::unsettled_say_requests(&session.facts, &session.reader, place)
        })
    }
    /// Record what became of a say request, now.
    pub fn record_speech(
        &self,
        request: Id,
        outcome: discord_model::SayOutcome<'_>,
    ) -> Result<Commit> {
        let what = match outcome {
            discord_model::SayOutcome::Started => "started",
            discord_model::SayOutcome::Played => "played",
            discord_model::SayOutcome::Failed(_) => "failed",
        };
        self.storage().publish(
            discord_model::say_outcome_fragment(
                request,
                outcome,
                discord_model::moment(crate::clock::now()?),
            ),
            format!("discord: say request {request:X} {what}"),
        )
    }
    /// The reasons a say request was failed for.
    #[cfg(test)]
    pub(crate) fn say_failures(&self, request: Id) -> Result<Vec<String>> {
        self.storage().with_session(|session| {
            find!(
                reason: discord_model::TextHandle,
                pattern!(&session.facts, [{
                    _?outcome @
                    metadata::tag: discord::kind_say_failed,
                    discord::say_request: request,
                    metadata::description: ?reason,
                }])
            )
            .map(|reason| discord_model::read_text(&session.reader, reason, "failure reason"))
            .collect()
        })
    }
    /// The store as it is now, to tell later whether anything arrived.
    pub fn store_snapshot(&self) -> Result<crate::storage::FacultySnapshot> {
        self.storage
            .with_authored(|writer, _| writer.store().snapshot().context("freeze the store"))
    }
    /// Prove that this process can publish to the Discord collection.
    pub fn preflight_write(&self) -> Result<()> {
        self.storage().preflight_write()
    }
    pub fn channels_list(&self, guild: Option<&str>) -> Result<ChannelListing> {
        if let Some(guild) = guild {
            discord_model::validate_snowflake(guild)?;
        }
        list_channels(&self.token_stored()?, guild)
    }
    /// Address the channel `channel_id` to the people `people` names (Relations
    /// labels, aliases or ids), the whole set: it replaces whoever the
    /// channel was addressed to. No people: the channel is addressed to
    /// nobody in particular again. Nothing is published when the channel is
    /// already addressed to exactly them.
    pub fn address_channel(&self, channel_id: &str, people: &[String]) -> Result<AddressedChannel> {
        discord_model::validate_snowflake(channel_id).context("invalid Discord channel id")?;
        self.preflight_write()?;
        let storage = self.storage();
        storage.with_session(|session| {
            let (relations, reader) = storage.relations(session)?;
            let mut addressees = BTreeMap::new();
            for person in people {
                let id = crate::relations::resolve_person(&reader, &relations, person, false)?
                    .require_unique("person", person)?;
                addressees.insert(id, person_label(&reader, &relations, id));
            }
            let handle: discord_model::TextHandle = channel_id.to_owned().to_blob().get_handle();
            let before = discord_model::channel_addressing(&session.facts)
                .remove(&handle)
                .unwrap_or_default();
            let wanted: BTreeSet<Id> = addressees.keys().copied().collect();
            let settled = match before.current.len() {
                0 => wanted.is_empty(),
                1 => before.addressees == wanted,
                _ => false,
            };
            let mut addressing = None;
            if !settled {
                let (fragment, id) = discord_model::channel_addressing_fragment(
                    channel_id,
                    wanted.iter().copied(),
                    before.current.iter().copied(),
                )?;
                let whom = if addressees.is_empty() {
                    "nobody in particular".to_owned()
                } else {
                    addressees.values().cloned().collect::<Vec<_>>().join(", ")
                };
                session.commit(
                    fragment,
                    format!("discord: address channel {channel_id} to {whom}"),
                )?;
                addressing = Some(id);
            }
            Ok(AddressedChannel {
                channel_id: channel_id.to_owned(),
                published: addressing,
                addressees: addressees.into_iter().collect(),
            })
        })
    }
    /// Every addressed channel and who it is addressed to now, by channel id,
    /// over what this observation could load, with a note for each of the
    /// Discord and Relations collections that left something out.
    pub fn channel_addressing(&self) -> Result<(Vec<AddressedChannel>, Vec<String>)> {
        let storage = self.storage();
        storage.with_session_read(|session| {
            let mut notes = Vec::new();
            notes.extend(crate::storage::unread_foundations_note(
                "Discord",
                &session.unread,
            ));
            let (relations, reader, unread_relations) = storage.relations_read(session)?;
            notes.extend(crate::storage::unread_foundations_note(
                "Relations",
                &unread_relations,
            ));
            let mut channels = Vec::new();
            for (handle, addressing) in discord_model::channel_addressing(&session.facts) {
                channels.push(AddressedChannel {
                    channel_id: discord_model::read_text(
                        &session.reader,
                        handle,
                        "Discord channel id",
                    )?,
                    published: None,
                    addressees: addressing
                        .addressees
                        .into_iter()
                        .map(|id| (id, person_label(&reader, &relations, id)))
                        .collect(),
                });
            }
            channels.sort_by(|left, right| left.channel_id.cmp(&right.channel_id));
            Ok((channels, notes))
        })
    }
}

impl Discord {
    /// Request exclusive voice notifications in the voice channel
    /// `channel_id` for `persona` (a Relations label, alias or id: the
    /// requester itself) from now until `end`
    /// ([`discord_model::exclusive_request_fragment`]). Voice is shared by
    /// default; while the period is active, `discord live` publishes what is
    /// said there as notifying the requester only. Recorded in the discord
    /// collection, with no call to Discord.
    pub fn request_exclusive_voice(
        &self,
        channel_id: &str,
        persona: &str,
        end: Epoch,
    ) -> Result<ExclusiveVoice> {
        discord_model::validate_snowflake(channel_id).context("invalid Discord channel id")?;
        self.preflight_write()?;
        let storage = self.storage();
        storage.with_session(|session| {
            let (relations, reader) = storage.relations(session)?;
            let requester = crate::relations::resolve_person(&reader, &relations, persona, false)?
                .require_unique("person", persona)?;
            let label = person_label(&reader, &relations, requester);
            let now = crate::clock::now()?;
            ensure!(
                end > now,
                "an exclusive period must end after now (it would end at {end})"
            );
            // One holder at a time: a channel with a period still standing
            // (pending or applied) takes no other request.
            let key = now.to_tai_duration().total_nanoseconds();
            let handle: discord_model::TextHandle = channel_id.to_owned().to_blob().get_handle();
            if let Some(standing) = discord_model::exclusive_periods(&session.facts)
                .into_iter()
                .filter(|period| period.channel_id == handle && period.end > key)
                .min_by_key(|period| (period.start, period.id))
            {
                let state = if standing.applied_at.is_some() { "applied" } else { "pending" };
                let until = epoch_of(standing.end);
                if standing.recipients.contains(&requester) {
                    bail!(
                        "{label} already has an exclusive voice period in channel {channel_id} \
                         ({state}, until {until}); end it first"
                    );
                }
                let whom = standing
                    .recipients
                    .iter()
                    .map(|id| person_label(&reader, &relations, *id))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "channel {channel_id} already has an exclusive voice period for {whom} \
                     ({state}, until {until}): one holder at a time, so ask again once it ends"
                );
            }
            let (fragment, period) =
                discord_model::exclusive_request_fragment(channel_id, requester, now, end)?;
            session.commit(
                fragment,
                format!(
                    "discord: exclusive voice notifications in channel {channel_id} for {label} until {end}"
                ),
            )?;
            Ok(ExclusiveVoice {
                period,
                channel_id: channel_id.to_owned(),
                recipients: vec![(requester, label)],
                start: now,
                end,
                ended_by: Vec::new(),
                applied: None,
                behind: Vec::new(),
                lines: 0,
            })
        })
    }
    /// End now every active exclusive period `persona` requested in
    /// `channel_id` ([`discord_model::exclusive_end_fragment`]). Lines
    /// already published in them keep their recipients; what is said after
    /// the end reaches `discord live` is shared again. The periods it ended,
    /// with the end record; none when the persona had no active period there.
    pub fn end_exclusive_voice(
        &self,
        channel_id: &str,
        persona: &str,
    ) -> Result<Vec<ExclusiveVoice>> {
        discord_model::validate_snowflake(channel_id).context("invalid Discord channel id")?;
        self.preflight_write()?;
        let storage = self.storage();
        storage.with_session(|session| {
            let (relations, reader) = storage.relations(session)?;
            let requester = crate::relations::resolve_person(&reader, &relations, persona, false)?
                .require_unique("person", persona)?;
            let now = crate::clock::now()?;
            let key = now.to_tai_duration().total_nanoseconds();
            let handle: discord_model::TextHandle = channel_id.to_owned().to_blob().get_handle();
            let active: Vec<discord_model::ExclusivePeriod> =
                discord_model::exclusive_periods(&session.facts)
                    .into_iter()
                    .filter(|period| {
                        period.channel_id == handle
                            && period.end > key
                            && period.recipients.contains(&requester)
                    })
                    .collect();
            if active.is_empty() {
                return Ok(Vec::new());
            }
            let (fragment, end_record) = discord_model::exclusive_end_fragment(
                active.iter().map(|period| period.id),
                now,
                now,
            )?;
            session.commit(
                fragment,
                format!(
                    "discord: end {} exclusive voice period(s) in channel {channel_id}",
                    active.len()
                ),
            )?;
            Ok(active
                .into_iter()
                .map(|period| ExclusiveVoice {
                    period: period.id,
                    channel_id: channel_id.to_owned(),
                    recipients: period
                        .recipients
                        .iter()
                        .map(|id| (*id, person_label(&reader, &relations, *id)))
                        .collect(),
                    start: epoch_of(period.start),
                    end: now,
                    ended_by: vec![end_record],
                    applied: applied_by(&session.facts, &session.reader, &period),
                    behind: Vec::new(),
                    lines: 0,
                })
                .collect())
        })
    }
    /// Every exclusive voice period, newest first, active or ended, with how
    /// many lines `discord live` has published in each: an active period no
    /// line names may not have reached it yet, or nothing was said. With a
    /// note for each of the Discord and Relations collections that left
    /// something out.
    /// Wait up to `timeout` for a `discord live` to apply the exclusive
    /// period `period`, reading its status twice a second; the period as it
    /// stands when it is applied, has ended, or the time is up (still
    /// pending: `applied` is None), with the last read's notes on what it
    /// could not load. Speak only once it is applied.
    pub fn wait_exclusive_applied(
        &self,
        period: Id,
        timeout: Duration,
    ) -> Result<(ExclusiveVoice, Vec<String>)> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let (periods, notes) = self.exclusive_voice_periods()?;
            let current = periods
                .into_iter()
                .find(|candidate| candidate.period == period)
                .ok_or_else(|| anyhow!("exclusive voice period {period:X} is not readable"))?;
            let ended = current.end <= crate::clock::now()?;
            if current.applied.is_some() || ended || std::time::Instant::now() >= deadline {
                return Ok((current, notes));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    pub fn exclusive_voice_periods(&self) -> Result<(Vec<ExclusiveVoice>, Vec<String>)> {
        let storage = self.storage();
        storage.with_session_read(|session| {
            let mut notes = Vec::new();
            notes.extend(crate::storage::unread_foundations_note(
                "Discord",
                &session.unread,
            ));
            let (relations, reader, unread_relations) = storage.relations_read(session)?;
            notes.extend(crate::storage::unread_foundations_note(
                "Relations",
                &unread_relations,
            ));
            let mut exclusive = Vec::new();
            let all = discord_model::exclusive_periods(&session.facts);
            let now = crate::clock::tai_nanoseconds_now()?;
            for period in all.clone() {
                let behind: Vec<String> = if period.applied_at.is_none() {
                    all.iter()
                        .filter(|other| {
                            other.id != period.id
                                && other.channel_id == period.channel_id
                                && other.applied_at.is_some()
                                && other.end > now
                        })
                        .flat_map(|other| other.recipients.iter())
                        .map(|id| person_label(&reader, &relations, *id))
                        .collect()
                } else {
                    Vec::new()
                };
                let id = period.id;
                let lines = [
                    discord::kind_exclusive_message,
                    discord::kind_exclusive_sentence,
                ]
                .into_iter()
                .map(|tag| {
                    find!(
                        line: Id,
                        pattern!(&session.facts, [{
                            ?line @ metadata::tag: &tag, discord::exclusive_period: id,
                        }])
                    )
                    .count()
                })
                .sum();
                exclusive.push(ExclusiveVoice {
                    period: id,
                    channel_id: discord_model::read_text(
                        &session.reader,
                        period.channel_id,
                        "Discord channel id",
                    )?,
                    recipients: period
                        .recipients
                        .iter()
                        .map(|id| (*id, person_label(&reader, &relations, *id)))
                        .collect(),
                    start: epoch_of(period.start),
                    end: epoch_of(period.end),
                    applied: applied_by(&session.facts, &session.reader, &period),
                    behind,
                    ended_by: period.ended_by.into_iter().collect(),
                    lines,
                });
            }
            exclusive.sort_by(|a, b| b.start.cmp(&a.start).then(a.period.cmp(&b.period)));
            Ok((exclusive, notes))
        })
    }
}

/// When a period was first applied, and the bot user ids of the publishers
/// that applied it; None while it is pending.
fn applied_by(
    facts: &impl triblespace::core::query::TriblePattern,
    reader: &impl BlobStoreGet,
    period: &discord_model::ExclusivePeriod,
) -> Option<(Epoch, Vec<String>)> {
    let at = period.applied_at?;
    let publishers = period
        .applied_by
        .iter()
        .map(|&user| {
            find!(
                handle: discord_model::TextHandle,
                pattern!(facts, [{ user @ discord::user_id: ?handle }])
            )
            .find_map(|handle| discord_model::read_text(reader, handle, "Discord user id").ok())
            .unwrap_or_else(|| format!("{user:X}"))
        })
        .collect();
    Some((epoch_of(at), publishers))
}

fn epoch_of(tai_nanoseconds: i128) -> Epoch {
    Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(tai_nanoseconds))
}

/// One exclusive voice notification period ([`Discord::request_exclusive_voice`],
/// [`Discord::end_exclusive_voice`], [`Discord::exclusive_voice_periods`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExclusiveVoice {
    pub period: Id,
    pub channel_id: String,
    /// Who it notifies (the requester), with the label Relations knows
    /// them by.
    pub recipients: Vec<(Id, String)>,
    pub start: Epoch,
    /// When it ends, or ended: end records taken into account.
    pub end: Epoch,
    /// The end records that ended it early.
    pub ended_by: Vec<Id>,
    /// When a `discord live` first applied it and the bot user ids of the
    /// publishers that did; None while it is only requested (pending).
    pub applied: Option<(Epoch, Vec<String>)>,
    /// While it is pending: who holds the channel's applied period that
    /// stands now, if one does (it waits behind it).
    pub behind: Vec<String>,
    /// Lines `discord live` published in it, as far as this read sees.
    pub lines: usize,
}

/// Who a channel is addressed to ([`Discord::address_channel`],
/// [`Discord::channel_addressing`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressedChannel {
    pub channel_id: String,
    /// The addressing this call published, if it had to publish one.
    pub published: Option<Id>,
    /// Every addressee, with the label Relations knows them by (their id
    /// when it knows none).
    pub addressees: Vec<(Id, String)>,
}

/// A person's current Relations label, or their id when no profile reads.
fn person_label(reader: &impl BlobStoreGet, relations: &FactArchive, person: Id) -> String {
    crate::relations::current_profile(relations, person)
        .ok()
        .and_then(|profile| crate::relations::read_text(reader, profile.label).ok())
        .unwrap_or_else(|| format!("{person:X}"))
}

#[derive(Clone, Copy)]
struct DiscordStorage<'a> {
    storage: &'a crate::storage::Storage,
}

#[derive(Clone)]
struct CollectionView {
    facts: FactArchive,
    reader: AcquiringReader<FacultySnapshot>,
    /// What the read of `facts` could not load; empty for a complete read.
    unread: Support<SimpleArchive>,
}

struct DiscordSession<'a> {
    writer: Authored<'a>,
    runtime: &'a std::sync::Arc<tokio::runtime::Runtime>,
    collection: Collection<SimpleArchive>,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
    facts: FactArchive,
    reader: AcquiringReader<FacultySnapshot>,
    /// Whether this session refuses a read that leaves a foundation out
    /// ([`DiscordStorage::with_session`]) or answers over the rest
    /// ([`DiscordStorage::with_session_read`]); a commit reads again the
    /// same way.
    complete: bool,
    /// What the read of `facts` could not load; always empty when
    /// `complete`.
    unread: Support<SimpleArchive>,
}

/// The Discord facts of `rank9` in `reader`, and what the read could not
/// load: refused when `complete` is asked for ([`crate::storage::acquire_facts`]),
/// else carried beside them.
fn read_discord_facts(
    reader: &AcquiringReader<FacultySnapshot>,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
    complete: bool,
) -> Result<(FactArchive, Support<SimpleArchive>)> {
    let (facts, unread) = crate::storage::acquire_facts_read(reader, rank9)?.into_parts();
    if complete && !unread.is_empty() {
        return Err(crate::storage::IncompleteAttachedRead { unread }.into());
    }
    Ok((facts, unread))
}

impl CollectionView {
    /// What this view could not load, as the note a frontend shows.
    fn notes(&self) -> Vec<String> {
        crate::storage::unread_foundations_note("Discord", &self.unread)
            .into_iter()
            .collect()
    }
}

impl DiscordSession<'_> {
    fn view(&self) -> CollectionView {
        CollectionView {
            facts: self.facts.clone(),
            reader: self.reader.clone(),
            unread: self.unread.clone(),
        }
    }

    fn commit(&mut self, fragment: Fragment, description: String) -> Result<Commit> {
        let commit = commit_discord_fragment(
            &mut self.writer,
            self.runtime,
            self.collection,
            fragment,
            description,
        )?;
        self.reader = AcquiringReader::new(
            self.writer
                .store()
                .snapshot()
                .context("freeze Discord fact collection after commit")?,
            self.runtime.clone(),
        );
        (self.facts, self.unread) = read_discord_facts(&self.reader, self.rank9, self.complete)
            .context("read maintained Discord fact collection after commit")?;
        Ok(commit)
    }
}

/// Commit `fragment` into `collection` and derive this key's own leaves
/// into the views, refusing to call the commit done if no reader can see
/// it. Merges are the maintenance daemon's. Nothing of the collection is
/// read first, so an append never waits on a foundation that is away.
fn commit_discord_fragment(
    writer: &mut Authored<'_>,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    collection: Collection<SimpleArchive>,
    mut fragment: Fragment,
    description: String,
) -> Result<Commit> {
    fragment.describe_with(entity! { metadata::description: description });
    let commit = writer
        .commit(collection, fragment)
        .context("publish Discord collection fragment")?;
    runtime
        .block_on(writer.ensure_downstream_report(collection))
        .context("Discord fragment was committed, but ensuring its derived views failed")?;
    Ok(commit)
}

fn publisher(author: Author) -> Id {
    match author {
        Author::Legacy(key) => discord_model::publisher_id(key.as_bytes()),
        Author::Keyed(handle) => discord_model::publisher_id(&handle.raw),
    }
}

impl DiscordStorage<'_> {
    fn open_collection(
        &self,
        writer: &mut Authored<'_>,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<Collection<SimpleArchive>> {
        let node = writer.key().id();
        self.storage
            .open_collection_read_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)
    }

    /// Check the same identity that will sign, before the HTTP request.
    fn preflight_write(&self) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let collection = self.open_collection(writer, runtime)?;
            writer.preflight_write(collection, runtime)
        })
    }

    /// The Relations collection as the session's store holds it, read only:
    /// who a person label names. Read as maintenance left it, never
    /// maintained here.
    fn relations(
        &self,
        session: &mut DiscordSession<'_>,
    ) -> Result<(FactArchive, AcquiringReader<FacultySnapshot>)> {
        let node = session.writer.key().id();
        let source = self.storage.open_collection_read_as(
            session.writer.store(),
            crate::schemas::relations::DEFAULT_SCOPE_ID,
            &node,
            session.runtime,
        )?;
        let succinct = session
            .writer
            .store()
            .attach(source, simple_to_succinct())
            .context("register Relations Succinct collection")?;
        let rank9 = session
            .writer
            .store()
            .attach(source, raw_to_rank9(succinct))
            .context("register Relations Rank9 collection")?;
        let reader = AcquiringReader::new(
            session
                .writer
                .store()
                .snapshot()
                .context("freeze Relations fact collection")?,
            session.runtime.clone(),
        );
        let facts = crate::storage::acquire_facts(&reader, rank9)
            .context("read Relations fact collection")?;
        Ok((facts, reader))
    }

    /// [`Self::relations`] over what this observation could load, with the
    /// foundations it could not.
    fn relations_read(
        &self,
        session: &mut DiscordSession<'_>,
    ) -> Result<(
        FactArchive,
        AcquiringReader<FacultySnapshot>,
        Support<SimpleArchive>,
    )> {
        let node = session.writer.key().id();
        let source = self.storage.open_collection_read_as(
            session.writer.store(),
            crate::schemas::relations::DEFAULT_SCOPE_ID,
            &node,
            session.runtime,
        )?;
        let succinct = session
            .writer
            .store()
            .attach(source, simple_to_succinct())
            .context("register Relations Succinct collection")?;
        let rank9 = session
            .writer
            .store()
            .attach(source, raw_to_rank9(succinct))
            .context("register Relations Rank9 collection")?;
        let reader = AcquiringReader::new(
            session
                .writer
                .store()
                .snapshot()
                .context("freeze Relations fact collection")?,
            session.runtime.clone(),
        );
        let (facts, unread) = crate::storage::acquire_facts_read(&reader, rank9)
            .context("read Relations fact collection")?
            .into_parts();
        Ok((facts, reader, unread))
    }

    /// A writer's session over the complete collection: refused when a
    /// foundation cannot be loaded. Only for an answer absence would
    /// invalidate, in a caller that writes ([`Self::with_session_stored`] is
    /// the same for one that does not) --
    /// replaying an unsettled say request, superseding a binding or an
    /// addressing it saw, choosing whom to post as. When its read leaves a
    /// foundation out, it takes up what has arrived and this key has not
    /// attached yet, fetching bytes that are not here, as a write does after
    /// its commit, and reads once more
    /// ([`crate::storage::ensure_downstream`]): on 15 December 2026 one line
    /// another host's gateway wrote, here but not yet attached, refused
    /// every reply until maintenance reached it. What cannot be had still
    /// refuses, with the upkeep's own failure named beside it.
    fn with_session<T>(
        &self,
        operation: impl FnOnce(&mut DiscordSession<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_session_mode(true, true, operation)
    }

    /// [`Self::with_session`] for a caller that publishes nothing: as
    /// strict, but it takes nothing up, so it cannot write.
    fn with_session_stored<T>(
        &self,
        operation: impl FnOnce(&mut DiscordSession<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_session_mode(true, false, operation)
    }

    /// A session over what this observation could load, naming the rest in
    /// [`DiscordSession::unread`]: every read and pull.
    fn with_session_read<T>(
        &self,
        operation: impl FnOnce(&mut DiscordSession<'_>) -> Result<T>,
    ) -> Result<T> {
        self.with_session_mode(false, false, operation)
    }

    fn with_session_mode<T>(
        &self,
        complete: bool,
        take_up: bool,
        operation: impl FnOnce(&mut DiscordSession<'_>) -> Result<T>,
    ) -> Result<T> {
        self.storage.with_authored(|writer, runtime| {
            let collection = self.open_collection(writer, runtime)?;
            let read = |pile: &mut FacultyStore| -> Result<_> {
                let succinct = pile.attach(collection, simple_to_succinct())?;
                let rank9 = pile.attach(collection, raw_to_rank9(succinct))?;
                let reader = AcquiringReader::new(
                    pile.snapshot().context("freeze Discord fact collection")?,
                    runtime.clone(),
                );
                let (facts, unread) = read_discord_facts(&reader, rank9, false)
                    .context("read maintained Discord fact collection")?;
                Ok((rank9, reader, facts, unread))
            };
            let (mut maintained_rank9, mut store_snapshot, mut facts, mut unread) =
                read(writer.store())?;
            // Only what this read leaves out costs a strict session an
            // explicit bounded Succinct+Rank9 preparation and a second read;
            // a complete read pays nothing, and deferred search mappings
            // (like Archive BM25 on a shared collection) are not required here.
            let mut taken_up: Option<Result<()>> = None;
            if complete && take_up && !unread.is_empty() {
                let budget = triblespace::core::budget::Budget::SourceBytes(16 * 1024 * 1024);
                taken_up = Some((|| {
                    let _ = writer.acquire_unread_foundations(
                        runtime,
                        &unread,
                        16,
                        std::time::Duration::from_secs(5),
                    )?;
                    writer.prepare_fact_indexes(collection, budget)?;
                    writer.store().flush()?;
                    Ok(())
                })());
                (maintained_rank9, store_snapshot, facts, unread) = read(writer.store())?;
            }
            if complete && !unread.is_empty() {
                let error = anyhow::Error::from(crate::storage::IncompleteAttachedRead { unread });
                // Only on refusal: the preparation's own failure is named beside it.
                let error = match taken_up {
                    Some(Err(upkeep)) => error.context(format!(
                        "taking up what arrived first failed too: {upkeep:#}"
                    )),
                    Some(Ok(())) | None => error,
                };
                return Err(error.context("read maintained Discord fact collection"));
            }
            operation(&mut DiscordSession {
                writer: writer.reborrow(),
                runtime,
                collection,
                rank9: maintained_rank9,
                facts,
                reader: store_snapshot,
                complete,
                unread,
            })
        })
    }

    #[cfg(test)]
    fn view(&self) -> Result<CollectionView> {
        self.with_session(|session| Ok(session.view()))
    }

    #[cfg(test)]
    fn publisher(&self) -> Result<Id> {
        Ok(publisher(self.storage.node_key()?.author()))
    }

    /// Append without reading the facts, even if a foundation is away.
    fn publish(&self, fragment: Fragment, description: String) -> Result<Commit> {
        self.publish_as(|_| Ok(fragment), description)
    }

    /// Stamp voice observations with the author of this very commit.
    fn publish_as(
        &self,
        make: impl FnOnce(Author) -> Result<Fragment>,
        description: String,
    ) -> Result<Commit> {
        self.storage.with_authored(|writer, runtime| {
            let collection = self.open_collection(writer, runtime)?;
            let fragment = make(writer.author())?;
            commit_discord_fragment(writer, runtime, collection, fragment, description)
        })
    }
}

/// A reply target, when given, must be a Discord message id.
pub fn validate_reply_to(reply_to: Option<&str>) -> Result<()> {
    if let Some(target) = reply_to {
        discord_model::validate_snowflake(target)
            .with_context(|| format!("invalid message id to reply to '{target}'"))?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn send_with(
    storage: DiscordStorage<'_>,
    token: &str,
    channel_id: &str,
    text: &str,
    attachments: &[SendAttachment],
    reply_to: Option<&str>,
    post: impl FnOnce(&str, &str, &str, &[SendAttachment], Option<&str>) -> Result<JsonValue>,
    fetch: impl FnMut(&str, u64) -> Result<Vec<u8>>,
) -> Result<SendReceipt> {
    validate_send(channel_id, text, attachments)?;
    validate_reply_to(reply_to)?;
    storage
        .preflight_write()
        .context("preflight Discord collection WRITE admission")?;
    // A reply names a message stored in this channel, or nothing is posted:
    // the id comes from a read, and one the channel does not hold is a
    // mistaken target, never a reason to post an ordinary message instead.
    if let Some(target) = reply_to {
        let stored = storage.with_session_read(|session| {
            let stored = discord_model::message_stored_in(&session.facts, channel_id, target);
            // Not found while a foundation could not be loaded is not "not
            // stored": it may be there, so refuse for that reason instead.
            if !stored && !session.unread.is_empty() {
                return Err(anyhow::Error::from(crate::storage::IncompleteAttachedRead {
                    unread: session.unread.clone(),
                })
                .context(format!(
                    "message {target} was not found in channel {channel_id}, so nothing was sent"
                )));
            }
            Ok(stored)
        })?;
        ensure!(
            stored,
            "message {target} is not stored in channel {channel_id}, so nothing was sent; reply \
             to a message id that discord read shows for this channel (discord pull brings newer \
             messages in)"
        );
    }
    let payload = post(token, channel_id, text, attachments, reply_to)?;
    let remote_id = payload
        .get("id")
        .and_then(JsonValue::as_str)
        .unwrap_or("(unavailable)")
        .to_owned();
    (|| -> Result<SendReceipt> {
        let messages = parse_messages(vec![payload], channel_id)?;
        let message = messages.first().ok_or_else(|| anyhow!("Discord send response contained no message"))?;
        let message_id = message.external_id.as_str();
        // Observe what Discord returned, using ordinary intake, including CDN
        // bytes. Upload bytes are not evidence of a server's returned content.
        let mut fragment = build_ingest_fragment(&messages, None, None, fetch)?;
        fragment += discord_model::bot_account_fragment(&message.author_external_id)?;
        let commit = storage.publish(
            fragment,
            format!("discord: sent and observed message {message_id} in channel {channel_id}"),
        )?;
        Ok(SendReceipt {
            message_id: message_id.to_owned(),
            channel_id: channel_id.to_owned(),
            requested_reply_to: reply_to.map(str::to_owned),
            reply: message.reply.clone(),
            commit,
        })
    })().with_context(|| format!(
        "Discord message {remote_id} was sent in channel {channel_id}, but retention failed; do not resend"
    ))
}

pub(crate) fn post_message(token: &str, channel_id: &str, text: &str) -> Result<JsonValue> {
    post_message_with(token, channel_id, text, &[], None, None)
}

/// Which mentions in a message Discord may turn into pings: its
/// `allowed_mentions`, with no mention type parsed from the text (`parse`
/// empty: no @everyone, @here, role or user mention by syntax alone) and only
/// the listed users pinged. A send without one keeps Discord's default, which
/// pings every mention the text contains.
///
/// It never sets `replied_user`, which Discord documents as defaulting to
/// false: a reply sent with this policy does not mention the author of the
/// message it replies to. Nor does one sent without any: Discord documents
/// an omitted `allowed_mentions` on a regular message as equivalent to
/// `{"parse": ["users", "roles", "everyone"]}`, which leaves `replied_user`
/// at that same default.
/// https://docs.discord.com/developers/resources/message#allowed-mentions-object
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AllowedMentions {
    /// User snowflakes that may be pinged.
    pub users: Vec<String>,
}

impl AllowedMentions {
    /// Nobody is pinged, whatever the text says.
    pub fn nobody() -> Self {
        Self::default()
    }

    /// Only these users are pinged, and only where the text mentions them.
    pub fn only(users: impl IntoIterator<Item = String>) -> Self {
        Self {
            users: users.into_iter().collect(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        for user in &self.users {
            discord_model::validate_snowflake(user).context("an allowed mention")?;
        }
        Ok(())
    }

    fn to_json(&self) -> JsonValue {
        json!({ "parse": [], "users": self.users })
    }
}

/// Discord's `message_reference` for a reply to `message_id` in `channel_id`.
/// `fail_if_not_exists` is said outright: should the target be gone, Discord
/// refuses the send instead of posting it as an ordinary message.
fn reply_reference(channel_id: &str, message_id: &str) -> JsonValue {
    json!({
        "message_id": message_id,
        "channel_id": channel_id,
        "fail_if_not_exists": true,
    })
}

/// The JSON body of a text-only send, with its mention policy when given.
pub fn message_body(text: &str, mentions: Option<&AllowedMentions>) -> JsonValue {
    let mut body = json!({ "content": text });
    if let Some(mentions) = mentions {
        body["allowed_mentions"] = mentions.to_json();
    }
    body
}

fn message_request(
    client: &Client,
    url: &str,
    token: &str,
    channel_id: &str,
    text: &str,
    attachments: &[SendAttachment],
    mentions: Option<&AllowedMentions>,
    reply_to: Option<&str>,
) -> Result<reqwest::blocking::RequestBuilder> {
    validate_send(channel_id, text, attachments)?;
    validate_reply_to(reply_to)?;
    let request = client
        .post(url)
        .header("Authorization", authorization(token)?);
    if attachments.is_empty() {
        let mut body = message_body(text, mentions);
        if let Some(target) = reply_to {
            body["message_reference"] = reply_reference(channel_id, target);
        }
        return Ok(request.json(&body));
    }
    // https://docs.discord.com/developers/reference#uploading-files
    // Each attachment id names its matching files[n] multipart part.
    let metadata: Vec<_> = attachments
        .iter()
        .enumerate()
        .map(|(index, attachment)| json!({"id": index, "filename": attachment.filename}))
        .collect();
    let mut payload = json!({"attachments": metadata});
    if !text.is_empty() {
        payload["content"] = json!(text);
    }
    if let Some(mentions) = mentions {
        payload["allowed_mentions"] = mentions.to_json();
    }
    if let Some(target) = reply_to {
        payload["message_reference"] = reply_reference(channel_id, target);
    }
    let mut form = reqwest::blocking::multipart::Form::new().part(
        "payload_json",
        reqwest::blocking::multipart::Part::text(payload.to_string())
            .mime_str("application/json")?,
    );
    for (index, attachment) in attachments.iter().enumerate() {
        let media_type = file_capability::normalize_media_type(&attachment.media_type)?;
        form = form.part(
            format!("files[{index}]"),
            reqwest::blocking::multipart::Part::bytes(attachment.bytes.clone())
                .file_name(attachment.filename.clone())
                .mime_str(&media_type)?,
        );
    }
    Ok(request.multipart(form))
}

fn post_message_with(
    token: &str,
    channel_id: &str,
    text: &str,
    attachments: &[SendAttachment],
    mentions: Option<&AllowedMentions>,
    reply_to: Option<&str>,
) -> Result<JsonValue> {
    let client = build_client()?;
    let url = format!("{DISCORD_API_BASE}/channels/{channel_id}/messages");
    let response = message_request(
        &client,
        &url,
        token,
        channel_id,
        text,
        attachments,
        mentions,
        reply_to,
    )?
    .send()
    .with_context(|| {
        format!("Discord send outcome unknown in channel {channel_id}; do not resend automatically")
    })?;
    if !response.status().is_success() {
        let status = response.status();
        bail!("discord send failed ({status}) in channel {channel_id}; do not retry automatically");
    }
    response.json().with_context(|| format!(
        "Discord accepted the send in channel {channel_id}, but its response could not be decoded; retention failed; do not resend"
    ))
}

/// How one send reaches Discord ([`Discord::send_through`]): the post, and
/// the download of the attachment bytes Discord's returned message names,
/// which ordinary intake stores with the observation.
pub trait SendTransport {
    fn post(
        &mut self,
        token: &str,
        channel_id: &str,
        text: &str,
        attachments: &[SendAttachment],
        mentions: Option<&AllowedMentions>,
        reply_to: Option<&str>,
    ) -> Result<JsonValue>;
    fn attachment(&mut self, url: &str, limit: u64) -> Result<Vec<u8>>;
}

/// Discord's HTTPS API: the transport every real send uses.
pub struct Https;

impl SendTransport for Https {
    fn post(
        &mut self,
        token: &str,
        channel_id: &str,
        text: &str,
        attachments: &[SendAttachment],
        mentions: Option<&AllowedMentions>,
        reply_to: Option<&str>,
    ) -> Result<JsonValue> {
        post_message_with(token, channel_id, text, attachments, mentions, reply_to)
    }

    fn attachment(&mut self, url: &str, limit: u64) -> Result<Vec<u8>> {
        fetch_attachment_bytes(url, limit)
    }
}

#[derive(Debug, Clone)]
pub struct ReadOptions {
    pub channel_id: Option<String>,
    pub since: Option<String>,
    pub limit: usize,
    pub descending: bool,
}

/// Where ingestion reads Discord from: the REST API, or a stand-in under test.
pub trait Source {
    /// One page of a channel's messages, newest first, as Discord's
    /// `GET /channels/{id}/messages` returns it: with `after`, the `limit`
    /// messages right after that id; with `before`, the `limit` right before
    /// it; with neither, the newest `limit`.
    fn page(&mut self, channel_id: &str, request: PageRequest) -> Result<Vec<JsonValue>>;
    /// One message by its id, as `GET /channels/{id}/messages/{message}`
    /// returns it; None only when Discord answers that there is no such
    /// message (Unknown Message). Any other refusal, a permission the bot
    /// lacks included, is an error.
    fn message(&mut self, channel_id: &str, message_id: u64) -> Result<Option<JsonValue>>;
    /// The bytes of one attachment URL, refused beyond `limit` bytes.
    fn attachment(&mut self, url: &str, limit: u64) -> Result<Vec<u8>>;
}

/// Discord's REST API, as the bot a token names.
pub struct Rest {
    token: String,
}

impl Rest {
    pub fn new(token: String) -> Self {
        Self { token }
    }
}

impl Source for Rest {
    fn page(&mut self, channel_id: &str, request: PageRequest) -> Result<Vec<JsonValue>> {
        fetch_message_page(&self.token, channel_id, request)
    }

    fn message(&mut self, channel_id: &str, message_id: u64) -> Result<Option<JsonValue>> {
        fetch_message(&self.token, channel_id, message_id)
    }

    fn attachment(&mut self, url: &str, limit: u64) -> Result<Vec<u8>> {
        fetch_attachment_bytes(url, limit)
    }
}

/// One message object as the fragment ingestion stores for it, with its
/// message and channel ids.
fn message_fragment(
    message: JsonValue,
    fetch: impl FnMut(&str, u64) -> Result<Vec<u8>>,
) -> Result<(Fragment, String, String)> {
    let channel_id = required_snowflake(&message, "channel_id", "message")?;
    let messages = parse_messages(vec![message], &channel_id)?;
    // Logged here, for intake's gateway messages as for its REST fetches.
    unreadable_replies(&messages);
    let message_id = messages
        .first()
        .map(|message| message.external_id.clone())
        .expect("one parsed message");
    let fragment = build_ingest_fragment(&messages, None, None, fetch)?;
    Ok((fragment, message_id, channel_id))
}

/// The fragment [`Discord::observe`] stores for one message object.
#[cfg(test)]
pub(crate) fn observed_fragment(
    message: JsonValue,
    fetch: impl FnMut(&str, u64) -> Result<Vec<u8>>,
) -> Result<Fragment> {
    message_fragment(message, fetch).map(|(fragment, _, _)| fragment)
}

fn pull(storage: DiscordStorage<'_>, token: &str, options: PullOptions) -> Result<PullReport> {
    let source = &mut Rest::new(token.to_owned());
    storage.storage.scope(|owner| {
        let storage = DiscordStorage { storage: owner };
        let mut view = storage.with_session_read(|session| Ok(session.view()))?;
        let Some(channel_id) = options.channel_id.as_deref() else {
            let channels = list_visible_text_channels(token)?;
            let mut report = PullReport {
                all_visible: true,
                guilds: channels
                    .iter()
                    .map(|channel| channel.guild_id.as_str())
                    .collect::<BTreeSet<_>>()
                    .len(),
                channels: Vec::new(),
            };
            for channel in channels {
                let result = pull_channel(
                    storage,
                    &mut view,
                    source,
                    &channel.id,
                    None,
                    options.fetch_limit,
                    options.reconcile_limit,
                )
                .map_err(|error| format!("{error:#}"));
                report.channels.push(ChannelPull {
                    channel_id: channel.id,
                    name: channel.name,
                    result,
                });
            }
            return Ok(report);
        };
        let result = pull_channel(
            storage,
            &mut view,
            source,
            channel_id,
            None,
            options.fetch_limit,
            options.reconcile_limit,
        )?;
        Ok(PullReport {
            all_visible: false,
            guilds: 0,
            channels: vec![ChannelPull {
                channel_id: channel_id.to_owned(),
                name: String::new(),
                result: Ok(result),
            }],
        })
    })
}

/// Fetch a complete forward interval and one bounded recent reconciliation
/// window. The interval is appended only after every semantic payload and file
/// has been staged successfully.
fn pull_channel(
    storage: DiscordStorage<'_>,
    view: &mut CollectionView,
    source: &mut dyn Source,
    channel_id: &str,
    floor: Option<u64>,
    fetch_limit: u32,
    reconcile_limit: u32,
) -> Result<ChannelReceipt> {
    discord_model::validate_snowflake(channel_id).context("invalid channel id")?;
    let channel = discord_model::channel_fragment(channel_id)?
        .root()
        .expect("intrinsic channel has one root");
    let intervals = discord_model::channel_intervals(&view.facts, channel)?;
    // With a floor, coverage goes on from as far as it reaches from the
    // floor, whatever older coverage the channel has, and begins there as a
    // baseline when it reaches no further. Without one, it goes on from its
    // connected frontier, and a channel without any begins as a bounded
    // baseline. Recent edits are reconciled once something is covered.
    let (after, baseline, reconcile) = match floor {
        Some(floor) => {
            let reached = discord_model::reach(&intervals, floor);
            (Some(reached), reached == floor, reached > floor)
        }
        None => match discord_model::connected_frontier(&intervals) {
            Some(coverage) => (Some(coverage.through_inclusive), false, true),
            None => (None, true, false),
        },
    };
    let forward = fetch_complete_forward(after, baseline, fetch_limit, |request| {
        source.page(channel_id, request)
    })?;
    let recent_payloads = if reconcile {
        source.page(
            channel_id,
            PageRequest {
                after: None,
                before: None,
                limit: reconcile_limit,
            },
        )?
    } else {
        Vec::new()
    };

    let mut payloads = forward.payloads;
    payloads.extend(recent_payloads);
    let mut messages = parse_messages(payloads, channel_id)?;
    // Nothing at or below the floor is kept: the recent page reaches back
    // past it in a quiet channel.
    if let Some(floor) = floor {
        messages.retain(|message| {
            discord_model::validate_snowflake(&message.external_id)
                .expect("parsed messages have valid ids")
                > floor
        });
    }
    // Intake's pull records where the channel is heard from, with what it
    // stores or, while the collection does not have that yet, on its own.
    let intake = floor
        .map(|floor| discord_model::intake_fragment(channel_id, floor))
        .transpose()?;
    let unreadable = unreadable_replies(&messages);
    if messages.is_empty() {
        let mut commit = None;
        if let (Some(floor), Some(intake)) = (floor, intake) {
            let from = discord_model::heard_from(floor);
            if !exists!(pattern!(&view.facts, [{
                _?record @
                metadata::tag: discord::kind_intake,
                discord::channel: &channel,
                discord::heard_from: &from,
            }])) {
                let description = format!(
                    "discord: channel {channel_id} is heard from {}",
                    format_interval(from)
                );
                let (recorded, after) = storage.with_session_read(|session| {
                    let commit = session.commit(intake, description)?;
                    Ok((commit, session.view()))
                })?;
                *view = after;
                commit = Some(recorded);
            }
        }
        return Ok(ChannelReceipt {
            channel_id: channel_id.to_owned(),
            observations: 0,
            coverage: None,
            commit,
            more: false,
            unreadable_replies: unreadable,
            notes: view.notes(),
        });
    }

    let mut fragment =
        build_ingest_fragment(&messages, forward.coverage, Some(&*view), |url, limit| {
            source.attachment(url, limit)
        })?;
    if let Some(intake) = intake {
        fragment += intake;
    }
    let description = match forward.coverage {
        Some(interval) => format!(
            "discord: observed {} payloads in channel {channel_id}, covered ({}, {}]{}",
            messages.len(),
            interval.after_exclusive,
            interval.through_inclusive,
            if interval.baseline {
                " from bounded baseline"
            } else {
                ""
            },
        ),
        None => format!(
            "discord: reconciled {} recent payloads in channel {channel_id}",
            messages.len()
        ),
    };
    // The selected coverage remains frozen while REST payloads and attachments
    // are fetched. Reenter the local owner only after the fragment is complete.
    let (commit, after) = storage.with_session_read(|session| {
        let commit = session.commit(fragment, description)?;
        Ok((commit, session.view()))
    })?;
    *view = after;
    Ok(ChannelReceipt {
        channel_id: channel_id.to_owned(),
        observations: messages.len(),
        coverage: forward.coverage,
        commit: Some(commit),
        more: forward.more,
        unreadable_replies: unreadable,
        notes: view.notes(),
    })
}

/// One page of a channel's messages: at most `limit`, newest first, after
/// and before the given message ids.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageRequest {
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub limit: u32,
}

#[derive(Debug)]
struct ForwardBatch {
    payloads: Vec<JsonValue>,
    coverage: Option<discord_model::CoverageInterval>,
    /// The page budget ran out with a full page: there is more to read.
    more: bool,
}

fn fetch_message_page(
    token: &str,
    channel_id: &str,
    request: PageRequest,
) -> Result<Vec<JsonValue>> {
    let mut url = format!(
        "{DISCORD_API_BASE}/channels/{channel_id}/messages?limit={}",
        request.limit.clamp(1, 100)
    );
    if let Some(after) = request.after {
        url.push_str("&after=");
        url.push_str(&after.to_string());
    }
    if let Some(before) = request.before {
        url.push_str("&before=");
        url.push_str(&before.to_string());
    }
    let response = build_client()?
        .get(&url)
        .header("Authorization", authorization(token)?)
        .send()
        .with_context(|| format!("GET {url}"))?;
    if !response.status().is_success() {
        let status = response.status();
        bail!("discord read failed ({status})");
    }
    response.json().context("parse Discord message page")
}

/// Discord's JSON error code for a message that does not exist.
const UNKNOWN_MESSAGE: i64 = 10008;

/// One message by its id: None only when Discord answers 404 with Unknown
/// Message. A channel the bot may not read answers 403, and a page of it
/// comes back empty rather than refused, so neither says the message is gone.
fn fetch_message(token: &str, channel_id: &str, message_id: u64) -> Result<Option<JsonValue>> {
    let url = format!("{DISCORD_API_BASE}/channels/{channel_id}/messages/{message_id}");
    let response = build_client()?
        .get(&url)
        .header("Authorization", authorization(token)?)
        .send()
        .with_context(|| format!("GET {url}"))?;
    let status = response.status();
    if status.is_success() {
        return response.json().map(Some).context("parse Discord message");
    }
    let body = response.text().unwrap_or_default();
    if unknown_message(status.as_u16(), &body) {
        return Ok(None);
    }
    bail!("discord read of message {message_id} failed ({status})");
}

/// Whether an error answer is Discord saying the message does not exist.
fn unknown_message(status: u16, body: &str) -> bool {
    status == 404
        && serde_json::from_str::<JsonValue>(body)
            .ok()
            .and_then(|error| error["code"].as_i64())
            == Some(UNKNOWN_MESSAGE)
}

/// Read forward from `after` (the covered frontier, or the floor where
/// coverage is to begin): Discord answers `after=X` with the `limit` messages
/// right after X, newest first, so each page goes on from the newest id of the
/// one before, until a short page or [`FORWARD_PAGES`] pages. Every id in
/// `(after, newest read]` has then been read. Without `after`, the newest page
/// is a bounded baseline: `(oldest - 1, newest]`.
fn fetch_complete_forward<F>(
    after: Option<u64>,
    baseline: bool,
    limit: u32,
    mut fetch: F,
) -> Result<ForwardBatch>
where
    F: FnMut(PageRequest) -> Result<Vec<JsonValue>>,
{
    let limit = limit.clamp(1, 100);
    let Some(start) = after else {
        let payloads = fetch(PageRequest {
            after: None,
            before: None,
            limit,
        })?;
        let ids = checked_page_ids(&payloads, limit)?;
        let coverage = match (ids.iter().min(), ids.iter().max()) {
            (Some(oldest), Some(newest)) => Some(discord_model::CoverageInterval::new(
                oldest.saturating_sub(1),
                *newest,
                true,
            )?),
            _ => None,
        };
        return Ok(ForwardBatch {
            payloads,
            coverage,
            more: false,
        });
    };

    let mut payloads = Vec::new();
    let mut through = start;
    let mut more = false;
    for page in 1..=FORWARD_PAGES {
        let payload = fetch(PageRequest {
            after: Some(through),
            before: None,
            limit,
        })?;
        let ids = checked_page_ids(&payload, limit)?;
        if ids.iter().any(|id| *id <= through) {
            bail!("Discord after={through} page returned a non-forward message");
        }
        let Some(newest) = ids.iter().max().copied() else {
            break;
        };
        payloads.extend(payload);
        through = newest;
        if ids.len() < limit as usize {
            break;
        }
        more = page == FORWARD_PAGES;
    }
    let coverage = (through > start)
        .then(|| discord_model::CoverageInterval::new(start, through, baseline))
        .transpose()?;
    Ok(ForwardBatch {
        payloads,
        coverage,
        more,
    })
}

fn checked_page_ids(payloads: &[JsonValue], limit: u32) -> Result<Vec<u64>> {
    if payloads.len() > limit as usize {
        bail!(
            "Discord returned {} messages for a page limited to {limit}",
            payloads.len()
        );
    }
    let ids = payload_ids(payloads)?;
    if ids.iter().copied().collect::<BTreeSet<_>>().len() != ids.len() {
        bail!("Discord returned duplicate message ids within one page");
    }
    Ok(ids)
}

fn payload_ids(payloads: &[JsonValue]) -> Result<Vec<u64>> {
    payloads
        .iter()
        .map(|payload| {
            let raw = payload
                .get("id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| anyhow!("Discord message payload missing id"))?;
            discord_model::validate_snowflake(raw)
                .with_context(|| format!("invalid Discord message id '{raw}'"))
        })
        .collect()
}

#[derive(Debug, Clone)]
struct IncomingMessage {
    external_id: String,
    channel_external_id: String,
    author_external_id: String,
    author_display_name: Option<String>,
    content: String,
    created_at: Inline<NsTAIInterval>,
    edited_at: Option<Inline<NsTAIInterval>>,
    reply: ReplyRelation,
    attachments: Vec<AttachmentSource>,
    /// A system notice (a pin, a member joining) rather than something
    /// somebody wrote.
    system: bool,
}

#[derive(Debug, Clone)]
struct AttachmentSource {
    source_id: String,
    /// Ephemeral transport locator. Discord signs and refreshes this value; it
    /// must never participate in semantic identity or equality.
    url: String,
    filename: String,
    content_type: Option<String>,
    /// The size Discord declares.
    size: Option<u64>,
}

fn parse_messages(
    payloads: Vec<JsonValue>,
    expected_channel_id: &str,
) -> Result<Vec<IncomingMessage>> {
    discord_model::validate_snowflake(expected_channel_id)
        .context("invalid expected channel id")?;
    let mut messages = Vec::with_capacity(payloads.len());
    for payload in payloads {
        let external_id = required_snowflake(&payload, "id", "message")?;
        if let Some(actual_channel) = payload.get("channel_id").and_then(JsonValue::as_str) {
            discord_model::validate_snowflake(actual_channel)
                .context("invalid message channel_id")?;
            if actual_channel != expected_channel_id {
                bail!(
                    "Discord returned message {external_id} for channel {actual_channel}, expected {expected_channel_id}"
                );
            }
        }
        let content = payload
            .get("content")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let author = payload
            .get("author")
            .ok_or_else(|| anyhow!("message {external_id} missing author"))?;
        let author_external_id = required_snowflake(author, "id", "message author")?;
        let author_display_name = author
            .get("global_name")
            .and_then(JsonValue::as_str)
            .or_else(|| author.get("username").and_then(JsonValue::as_str))
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let timestamp = payload
            .get("timestamp")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| anyhow!("message {external_id} missing timestamp"))?;
        let created_at =
            parse_iso8601(timestamp).with_context(|| format!("parse timestamp '{timestamp}'"))?;
        let edited_at = payload
            .get("edited_timestamp")
            .and_then(JsonValue::as_str)
            .map(parse_iso8601)
            .transpose()
            .with_context(|| format!("parse edited timestamp for message {external_id}"))?;
        // A message without a type is a default one.
        let kind = payload.get("type").and_then(JsonValue::as_u64).unwrap_or(0);
        // An unreadable relation never refuses the message: it is stored
        // without one, and whoever stores it says so.
        let reply = replied_to(&payload, kind);

        let attachments = match payload.get("attachments") {
            None | Some(JsonValue::Null) => Vec::new(),
            Some(JsonValue::Array(values)) => values
                .iter()
                .map(|attachment| {
                    let source_id = required_snowflake(attachment, "id", "attachment")?;
                    let url = attachment
                        .get("url")
                        .and_then(JsonValue::as_str)
                        .filter(|url| !url.is_empty())
                        .ok_or_else(|| anyhow!("attachment {source_id} missing URL"))?
                        .to_owned();
                    let filename = attachment
                        .get("filename")
                        .and_then(JsonValue::as_str)
                        .filter(|name| !name.is_empty())
                        .ok_or_else(|| anyhow!("attachment {source_id} missing filename"))?
                        .to_owned();
                    let content_type = attachment
                        .get("content_type")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned);
                    let size = attachment.get("size").and_then(JsonValue::as_u64);
                    Ok(AttachmentSource {
                        source_id,
                        url,
                        filename,
                        content_type,
                        size,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => bail!("message {external_id} attachments field is not an array"),
        };

        messages.push(IncomingMessage {
            external_id,
            channel_external_id: expected_channel_id.to_owned(),
            author_external_id,
            author_display_name,
            content,
            created_at,
            edited_at,
            reply,
            attachments,
            system: !WRITTEN_MESSAGE_TYPES.contains(&kind),
        });
    }
    messages
        .sort_by_key(|message| discord_model::validate_snowflake(&message.external_id).unwrap());
    Ok(messages)
}

/// Discord's message type of a reply (`REPLY`).
/// https://docs.discord.com/developers/resources/message#message-object-message-types
const REPLY_MESSAGE_TYPE: u64 = 19;
/// Discord's message reference type of a reply (`DEFAULT`; an unset type is
/// this one). `FORWARD` (1) points at a message without replying to it.
/// https://docs.discord.com/developers/resources/message#message-reference-types
const DEFAULT_MESSAGE_REFERENCE: u64 = 0;

/// The parts of Discord's message reference a reply is read from.
/// https://docs.discord.com/developers/resources/message#message-reference-structure
#[derive(serde::Deserialize)]
struct MessageReference {
    #[serde(rename = "type")]
    kind: Option<u64>,
    message_id: Option<String>,
}

/// What a Discord message object of type `kind` replies to: the one place
/// intake and a sent message's retention both read it from.
///
/// A message is a reply only when its own type is `REPLY` and its
/// `message_reference` is of the reply type (`DEFAULT`, or unset); the target
/// is the reference's `message_id`. Every other message that carries a
/// reference is not a reply, whatever it names: a forward (reference type
/// `FORWARD`), and a pin notice, crosspost, channel follow, or thread
/// starter, whose references are `DEFAULT` too. The embedded
/// `referenced_message` only corroborates: it may be absent (Discord did not
/// fetch the target) or null (the target was deleted) on a reply all the
/// same, and it never makes a message a reply on its own.
///
/// A REPLY whose relation cannot be read (no reference at all, a malformed
/// reference, a missing or invalid target id, an embedded message naming
/// another message than the reference) is [`ReplyRelation::Unreadable`],
/// never an error: the rest
/// of the message is good, and refusing it would hold back every message
/// stored with it.
fn replied_to(payload: &JsonValue, kind: u64) -> ReplyRelation {
    if kind != REPLY_MESSAGE_TYPE {
        return ReplyRelation::NotReply;
    }
    let reference = match payload.get("message_reference") {
        None | Some(JsonValue::Null) => {
            return ReplyRelation::Unreadable(
                "it is a REPLY without a message_reference".to_owned(),
            )
        }
        Some(value) => match serde_json::from_value::<MessageReference>(value.clone()) {
            Ok(reference) => reference,
            Err(error) => {
                return ReplyRelation::Unreadable(format!("malformed message_reference: {error}"))
            }
        },
    };
    if reference.kind.unwrap_or(DEFAULT_MESSAGE_REFERENCE) != DEFAULT_MESSAGE_REFERENCE {
        return ReplyRelation::NotReply;
    }
    let Some(target) = reference.message_id else {
        return ReplyRelation::Unreadable("its message_reference names no message_id".to_owned());
    };
    if let Err(error) = discord_model::validate_snowflake(&target) {
        return ReplyRelation::Unreadable(format!("invalid reply target id '{target}': {error:#}"));
    }
    if let Some(embedded) = payload
        .get("referenced_message")
        .and_then(|message| message.get("id"))
        .and_then(JsonValue::as_str)
    {
        if embedded != target {
            return ReplyRelation::Unreadable(format!(
                "its message_reference names {target} but its referenced_message is {embedded}"
            ));
        }
    }
    ReplyRelation::Reply(target)
}

/// The messages of `messages` whose reply relation could not be read, each
/// logged as a warning when the batch is parsed: they are kept without it.
/// Whether they are then stored is up to the commit that follows.
fn unreadable_replies(messages: &[IncomingMessage]) -> Vec<UnreadableReply> {
    messages
        .iter()
        .filter_map(|message| match &message.reply {
            ReplyRelation::Unreadable(reason) => {
                eprintln!(
                    "[discord] message {} in channel {}: its reply relation is unreadable \
                     ({reason}); the message is kept without it",
                    message.external_id, message.channel_external_id
                );
                Some(UnreadableReply {
                    channel_id: message.channel_external_id.clone(),
                    message_id: message.external_id.clone(),
                    reason: reason.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

fn required_snowflake(value: &JsonValue, field: &str, subject: &str) -> Result<String> {
    let raw = value
        .get(field)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| anyhow!("{subject} missing {field}"))?;
    discord_model::validate_snowflake(raw)
        .with_context(|| format!("invalid {subject} {field} '{raw}'"))?;
    Ok(raw.to_owned())
}

/// Construct one complete self-contained collection fragment.
///
/// The fetch callback makes the validation-before-publication boundary
/// directly testable. Any attachment error aborts construction; callers have
/// not opened a writer yet and therefore cannot publish a receipt. An
/// attachment `stored` already holds the bytes of is built from those bytes
/// instead of fetched again, into the very facts a download would give, so
/// every observation carries its attachments whole: a reader that has this
/// fragment and not the earlier one still names every attachment. One
/// declared larger than [`MAX_ATTACHMENT_BYTES`] is recorded by name and size
/// alone.
fn build_ingest_fragment<F>(
    messages: &[IncomingMessage],
    coverage: Option<discord_model::CoverageInterval>,
    stored: Option<&CollectionView>,
    mut fetch: F,
) -> Result<Fragment>
where
    F: FnMut(&str, u64) -> Result<Vec<u8>>,
{
    if messages.is_empty() {
        if coverage.is_some() {
            bail!("an ingestion receipt requires at least one observed message");
        }
        return Ok(Fragment::empty());
    }

    let expected_channel = messages[0].channel_external_id.as_str();
    for message in messages {
        if message.channel_external_id != expected_channel {
            bail!("one Discord ingestion COMMIT cannot span channels");
        }
    }
    if let Some(interval) = coverage {
        let covers_observation = messages.iter().any(|message| {
            let id = discord_model::validate_snowflake(&message.external_id)
                .expect("parsed messages have valid ids");
            id > interval.after_exclusive && id <= interval.through_inclusive
        });
        if !covers_observation {
            bail!("an ingestion interval must cover at least one staged message");
        }
    }

    let mut fragment = Fragment::empty();
    let channel = discord_model::channel_fragment(expected_channel)?;
    let channel_id = channel.root().expect("intrinsic channel has one root");
    fragment += channel;

    #[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
    struct AttachmentKey {
        source_id: String,
        filename: String,
        content_type: Option<String>,
    }

    #[derive(Debug)]
    struct AttachmentTransport {
        urls: BTreeSet<String>,
        size: Option<u64>,
    }

    // Aggregate by stable Discord attachment id. Signed CDN URLs are merely
    // retryable transports and are intentionally absent from equality and
    // intrinsic identity.
    let mut transports: BTreeMap<AttachmentKey, AttachmentTransport> = BTreeMap::new();
    for source in messages.iter().flat_map(|message| &message.attachments) {
        let key = AttachmentKey {
            source_id: source.source_id.clone(),
            filename: file_capability::leaf_name(&source.filename),
            content_type: source.content_type.clone(),
        };
        transports
            .entry(key)
            .or_insert_with(|| AttachmentTransport {
                urls: BTreeSet::new(),
                size: source.size,
            })
            .urls
            .insert(source.url.clone());
    }

    let mut prepared_attachments: BTreeMap<AttachmentKey, (Id, Fragment)> = BTreeMap::new();
    for (key, transport) in transports {
        if let Some(size) = transport.size.filter(|size| *size > MAX_ATTACHMENT_BYTES) {
            let attachment = entity! { _ @
                metadata::tag: archive::kind_attachment,
                archive::attachment_source_id: key.source_id.clone(),
                archive::attachment_name: key.filename.clone(),
                archive::attachment_size_bytes: size,
            };
            let attachment_id = attachment
                .root()
                .expect("attachment occurrence has one exported root");
            prepared_attachments.insert(key, (attachment_id, attachment));
            continue;
        }
        // The same Discord attachment, stored with its bytes by an earlier
        // pull, whose bytes this pile holds: built from those.
        let mut bytes = stored.and_then(|view| {
            let source: discord_model::TextHandle = key.source_id.clone().to_blob().get_handle();
            let name: discord_model::TextHandle = key.filename.clone().to_blob().get_handle();
            find!(
                content: file_capability::ContentHandle,
                pattern!(&view.facts, [
                    {
                        _?attachment @
                        metadata::tag: archive::kind_attachment,
                        archive::attachment_source_id: &source,
                        archive::attachment_name: &name,
                        archive::attachment_file: _?file,
                    },
                    { _?file @ file::content: ?content },
                ])
            )
            .find_map(|content| view.reader.get::<Bytes, RawBytes>(content).ok())
        });
        let mut failures = Vec::new();
        for url in &transport.urls {
            if bytes.is_some() {
                break;
            }
            match fetch(url, MAX_ATTACHMENT_BYTES) {
                Ok(value) => bytes = Some(Bytes::from_source(value)),
                Err(error) => failures.push(format!("{url}: {error:#}")),
            }
        }
        let bytes = bytes.ok_or_else(|| {
            anyhow!(
                "fetch Discord attachment {} failed via every observed URL: {}",
                key.source_id,
                failures.join("; ")
            )
        })?;
        // Discord's content type is untrusted protocol input: a malformed one
        // degrades to the generic binary type instead of blocking the channel.
        let media_type = match key.content_type.as_deref() {
            Some(content_type) => file_capability::normalize_media_type_or_default(content_type),
            None => file_capability::infer_media_type(Path::new(&key.filename)).to_owned(),
        };
        let file_fragment = file_capability::stage(bytes, &key.filename, &media_type)
            .with_context(|| {
                format!("construct canonical file for attachment {}", key.source_id)
            })?;
        let file_id = file_fragment
            .root()
            .expect("canonical file fragment has one root");
        let mut attachment = entity! { _ @
            metadata::tag: archive::kind_attachment,
            archive::attachment_source_id: key.source_id.clone(),
            archive::attachment_name: key.filename.clone(),
            archive::attachment_file: file_id,
        };
        let attachment_id = attachment
            .root()
            .expect("attachment occurrence has one exported root");
        attachment += file_fragment;
        prepared_attachments.insert(key, (attachment_id, attachment));
    }

    for message in messages {
        let message_anchor = discord_model::message_anchor_fragment(&message.external_id)?;
        let message_anchor_id = message_anchor
            .root()
            .expect("intrinsic message anchor has one root");
        fragment += message_anchor;

        let author = discord_model::user_fragment(&message.author_external_id)?;
        let author_id = author.root().expect("intrinsic user anchor has one root");
        fragment += author;
        if let Some(display_name) = &message.author_display_name {
            fragment += entity! { _ @
                metadata::tag: discord::kind_user_profile,
                discord::user: author_id,
                archive::author_name: display_name.clone(),
            };
        }

        let reply_to = match message.reply.target() {
            Some(external) => {
                let anchor = discord_model::message_anchor_fragment(external)?;
                let id = anchor.root().expect("intrinsic reply anchor has one root");
                fragment += anchor;
                Some(id)
            }
            None => None,
        };

        let mut attachment_ids = Vec::with_capacity(message.attachments.len());
        for source in &message.attachments {
            let key = AttachmentKey {
                source_id: source.source_id.clone(),
                filename: file_capability::leaf_name(&source.filename),
                content_type: source.content_type.clone(),
            };
            let (id, attachment) = prepared_attachments
                .get(&key)
                .expect("every parsed attachment was prepared");
            attachment_ids.push(*id);
            fragment += attachment.clone();
        }

        fragment += entity! { _ @
            metadata::tag: archive::kind_message,
            discord::message: message_anchor_id,
            discord::channel: channel_id,
            archive::author: author_id,
            archive::content: message.content.clone(),
            metadata::created_at: message.created_at,
            archive::edited_at?: message.edited_at,
            archive::reply_to?: reply_to,
            archive::attachment*: attachment_ids,
        };
        if message.system {
            fragment += entity! { _ @
                metadata::tag: discord::kind_system_notice,
                discord::message: message_anchor_id,
            };
        }
    }

    // Keep this last: no receipt fragment exists until every semantic payload
    // and attachment above has validated and staged successfully.
    if let Some(interval) = coverage {
        fragment += discord_model::coverage_fragment(channel_id, interval);
    }
    Ok(fragment)
}

fn read_history(view: &CollectionView, options: &ReadOptions) -> Result<History> {
    let since = options
        .since
        .as_deref()
        .map(|value| parse_iso8601(value.trim()))
        .transpose()?;
    let channel_filter = options
        .channel_id
        .as_deref()
        .map(discord_model::channel_fragment)
        .transpose()?
        .map(|fragment| fragment.root().expect("intrinsic channel has one root"));
    let mut messages = discord_model::select_messages(&view.facts, channel_filter, since)?;
    let total = messages.len();
    let mut notes = view.notes();
    if options.limit > 0 && total > options.limit {
        messages = messages.split_off(total - options.limit);
        notes.push(format!(
            "showing newest {} of {total} Discord message version(s); pass a larger limit or limit=0 for all",
            options.limit
        ));
    }
    if options.descending {
        messages.reverse();
    }

    if messages.is_empty() {
        return Ok(History {
            channel_id: options.channel_id.clone(),
            messages: Vec::new(),
            notes,
        });
    }
    let channel_names = discord_model::channel_labels(&view.facts, &view.reader)?;
    let author_names = discord_model::user_labels(&view.facts, &view.reader)?;
    let mut rows = Vec::new();
    for message in messages {
        let content =
            discord_model::read_text(&view.reader, message.content, "Discord message content")?;
        let author = author_names
            .get(&message.author)
            .cloned()
            .unwrap_or_else(|| format!("{}", message.author));
        let channel_name = channel_names.get(&message.channel).cloned();
        let attached = attachment_views(&view.facts, &view.reader, &message.attachments);
        let message_ids = message_ids_of(&view.facts, &view.reader, message.anchor);
        let replies_to = reply_targets(&view.facts, &view.reader, &author_names, &message.reply_to);
        let speaker =
            discord_model::read_speaker_attribution(&view.facts, &view.reader, message.observation);
        rows.push(observed_message(
            message,
            channel_name,
            author,
            content,
            attached,
            message_ids,
            replies_to,
            speaker,
        ));
    }
    Ok(History {
        channel_id: options.channel_id.clone(),
        messages: rows,
        notes,
    })
}

/// One selected message version with its payloads read, as `read` shows it.
#[allow(clippy::too_many_arguments)]
fn observed_message(
    message: discord_model::SelectedMessageVersion,
    channel_name: Option<String>,
    author: String,
    content: String,
    attached: Vec<AttachmentView>,
    message_ids: Vec<String>,
    replies_to: Vec<ReplyTarget>,
    speaker: Option<discord_model::SpeakerAttribution>,
) -> ObservedMessage {
    ObservedMessage {
        observation: message.observation,
        anchor: message.anchor,
        created_at: message.created_at,
        edited_at: message.edited_at,
        channel: message.channel,
        channel_name,
        author,
        content,
        reply_to: message.reply_to,
        replies_to,
        attachments: message.attachments,
        attached,
        message_ids,
        presence: message.presence,
        speaker,
        variant_index: message.variant_index,
        variant_count: message.variant_count,
        alternative_index: message.alternative_index,
        alternative_count: message.alternative_count,
    }
}

/// The attachments `attachments` names, each with every name and stored
/// content the store asserts for it. A name whose text cannot be read is
/// shown as unreadable, with the reason, rather than failing the read; the
/// sets here are construction scratch only.
fn attachment_views<P, R>(facts: &P, reader: &R, attachments: &BTreeSet<Id>) -> Vec<AttachmentView>
where
    P: TriblePattern,
    R: BlobStoreGet,
{
    attachments
        .iter()
        .map(|&attachment| {
            let names: BTreeSet<String> = find!(
                name: discord_model::TextHandle,
                pattern!(facts, [{ attachment @ archive::attachment_name: ?name }])
            )
            .map(|name| readable(reader, name, "name", "Discord attachment name"))
            .collect();
            let contents: BTreeSet<file_capability::ContentHandle> = find!(
                content: file_capability::ContentHandle,
                pattern!(facts, [
                    { attachment @ archive::attachment_file: _?file },
                    { _?file @ file::content: ?content },
                ])
            )
            .collect();
            AttachmentView {
                attachment,
                names: names.into_iter().collect(),
                contents: contents.into_iter().collect(),
            }
        })
        .collect()
}

/// Each message `targets` names as one a shown message replies to: its
/// Discord ids, and, when observations of it are stored, the latest of them
/// (several when they diverge) by author label (`authors`, else the author's
/// id) and the start of its text. The latest is the one whose newest edit,
/// else creation, is newest, as a read selects. A text that cannot be read
/// is said to be unreadable; nothing here fails the read.
fn reply_targets<P, R>(
    facts: &P,
    reader: &R,
    authors: &BTreeMap<Id, String>,
    targets: &BTreeSet<Id>,
) -> Vec<ReplyTarget>
where
    P: TriblePattern,
    R: BlobStoreGet,
{
    resolve_reply_targets(
        facts,
        reader,
        targets,
        |_| true,
        |id| authors.get(&id).cloned(),
    )
}

/// Resolve only observations visible in the caller's view. A missing parent
/// still names its anchor and any available message IDs.
pub(crate) fn resolve_reply_targets<P: TriblePattern, R: BlobStoreGet>(
    facts: &P,
    reader: &R,
    targets: &BTreeSet<Id>,
    visible: impl Fn(Id) -> bool,
    author_name: impl Fn(Id) -> Option<String>,
) -> Vec<ReplyTarget> {
    targets
        .iter()
        .map(|&target| {
            // Construction scratch for one target: each observation's
            // version, and what it says.
            let mut versions: BTreeMap<Id, i128> = BTreeMap::new();
            let mut said: BTreeSet<(Id, Id, discord_model::TextHandle)> = BTreeSet::new();
            for (observation, author, content, created_at) in find!(
                (
                    observation: Id,
                    author: Id,
                    content: discord_model::TextHandle,
                    created_at: Inline<NsTAIInterval>,
                ),
                pattern!(facts, [{
                    ?observation @
                    metadata::tag: archive::kind_message,
                    discord::message: target,
                    archive::author: ?author,
                    archive::content: ?content,
                    metadata::created_at: ?created_at,
                }])
            ) {
                if !visible(observation) {
                    continue;
                }
                let created = discord_model::interval_key(created_at);
                let version = versions.entry(observation).or_insert(i128::MIN);
                *version = (*version).max(created);
                said.insert((observation, author, content));
            }
            for (&observation, version) in versions.iter_mut() {
                if let Some(edited) = find!(
                    edited: Inline<NsTAIInterval>,
                    pattern!(facts, [{ observation @ archive::edited_at: ?edited }])
                )
                .map(discord_model::interval_key)
                .max()
                {
                    *version = edited;
                }
            }
            let latest = versions.values().copied().max();
            let quotes: BTreeSet<ReplyQuote> = said
                .into_iter()
                .filter(|(observation, _, _)| Some(versions[observation]) == latest)
                .map(|(_, author, content)| ReplyQuote {
                    author: author_name(author).unwrap_or_else(|| format!("{author}")),
                    snippet: match discord_model::read_text(reader, content, "replied-to content") {
                        Ok(text) => snippet(&text),
                        Err(_) => "(text unreadable here)".to_owned(),
                    },
                })
                .collect();
            ReplyTarget {
                anchor: target,
                message_ids: message_ids_of(facts, reader, target),
                quotes: quotes.into_iter().collect(),
            }
        })
        .collect()
}

/// The start of `text` as a reply pointer shows it: whitespace runs folded
/// to one space, at most [`REPLY_SNIPPET_CHARS`] characters, "…" when cut.
fn snippet(text: &str) -> String {
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.chars().count() <= REPLY_SNIPPET_CHARS {
        return folded;
    }
    let mut cut: String = folded.chars().take(REPLY_SNIPPET_CHARS).collect();
    cut.push('…');
    cut
}

/// The Discord message ids `anchor` asserts (ordinarily one), sorted.
fn message_ids_of<P, R>(facts: &P, reader: &R, anchor: Id) -> Vec<String>
where
    P: TriblePattern,
    R: BlobStoreGet,
{
    let ids: BTreeSet<String> = find!(
        id: discord_model::TextHandle,
        pattern!(facts, [{ anchor @ discord::message_id: ?id }])
    )
    .map(|id| readable(reader, id, "message id", "Discord message id"))
    .collect();
    ids.into_iter().collect()
}

/// A text the store names, or what stopped it being read: "unreadable" with
/// the reason, never a claim that the blob is absent.
fn readable<R: BlobStoreGet>(
    reader: &R,
    handle: discord_model::TextHandle,
    what: &str,
    label: &str,
) -> String {
    discord_model::read_text(reader, handle, label).unwrap_or_else(|error| {
        format!(
            "({what} {} unreadable: {})",
            hex::encode_upper(handle.raw),
            // The whole cause chain on one line ("context: cause: ..."),
            // not only the outermost context.
            format!("{error:#}").replace('\n', " ")
        )
    })
}

struct VisibleChannel {
    id: String,
    name: String,
    guild_id: String,
}

fn list_visible_text_channels(token: &str) -> Result<Vec<VisibleChannel>> {
    let client = build_client()?;
    let guilds: Vec<JsonValue> = client
        .get(format!("{DISCORD_API_BASE}/users/@me/guilds"))
        .header("Authorization", authorization(token)?)
        .send()
        .context("GET /users/@me/guilds")?
        .error_for_status()
        .context("guilds request failed")?
        .json()
        .context("parse guilds response")?;

    let mut out = Vec::new();
    for guild in guilds {
        let guild_id = guild.get("id").and_then(JsonValue::as_str).unwrap_or("");
        if discord_model::validate_snowflake(guild_id).is_err() {
            continue;
        }
        let channels: Vec<JsonValue> = client
            .get(format!("{DISCORD_API_BASE}/guilds/{guild_id}/channels"))
            .header("Authorization", authorization(token)?)
            .send()
            .with_context(|| format!("GET /guilds/{guild_id}/channels"))?
            .error_for_status()
            .with_context(|| format!("channels request for guild {guild_id} failed"))?
            .json()
            .with_context(|| format!("parse channels for guild {guild_id}"))?;
        for channel in channels {
            let kind = channel
                .get("type")
                .and_then(JsonValue::as_i64)
                .unwrap_or(-1);
            if !matches!(kind, 0 | 5 | 15) {
                continue;
            }
            let id = channel.get("id").and_then(JsonValue::as_str).unwrap_or("");
            if discord_model::validate_snowflake(id).is_err() {
                continue;
            }
            out.push(VisibleChannel {
                id: id.to_owned(),
                name: channel
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned(),
                guild_id: guild_id.to_owned(),
            });
        }
    }
    Ok(out)
}

fn list_channels(token: &str, guild_filter: Option<&str>) -> Result<ChannelListing> {
    if let Some(filter) = guild_filter {
        discord_model::validate_snowflake(filter).context("invalid guild filter")?;
    }
    let client = build_client()?;
    let guilds: Vec<JsonValue> = client
        .get(format!("{DISCORD_API_BASE}/users/@me/guilds"))
        .header("Authorization", authorization(token)?)
        .send()
        .context("GET /users/@me/guilds")?
        .error_for_status()
        .context("guilds request failed")?
        .json()
        .context("parse guilds response")?;
    if guilds.is_empty() {
        return Ok(ChannelListing {
            bot_in_any_guild: false,
            guilds: Vec::new(),
        });
    }

    let mut result = Vec::new();
    for guild in guilds {
        let guild_id = guild
            .get("id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| anyhow!("Discord guild missing id"))?;
        discord_model::validate_snowflake(guild_id).context("invalid Discord guild id")?;
        if guild_filter.is_some_and(|filter| filter != guild_id) {
            continue;
        }
        let guild_name = guild
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or("<unnamed>");

        let channels: Vec<JsonValue> = client
            .get(format!("{DISCORD_API_BASE}/guilds/{guild_id}/channels"))
            .header("Authorization", authorization(token)?)
            .send()
            .with_context(|| format!("GET /guilds/{guild_id}/channels"))?
            .error_for_status()
            .with_context(|| format!("channels request for guild {guild_id} failed"))?
            .json()
            .with_context(|| format!("parse channels for guild {guild_id}"))?;
        let mut rows = Vec::new();
        for channel in &channels {
            let id = channel
                .get("id")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| anyhow!("Discord channel missing id"))?;
            discord_model::validate_snowflake(id).context("invalid Discord channel id")?;
            let name = channel
                .get("name")
                .and_then(JsonValue::as_str)
                .unwrap_or("<unnamed>");
            let kind = channel
                .get("type")
                .and_then(JsonValue::as_i64)
                .unwrap_or(-1);
            rows.push((kind, id, name));
        }
        rows.sort_by_key(|(kind, _, _)| match kind {
            4 => 0,
            0 | 5 => 1,
            15 => 2,
            _ => 3,
        });
        result.push(GuildChannels {
            id: guild_id.to_owned(),
            name: guild_name.to_owned(),
            channels: rows
                .into_iter()
                .map(|(kind, id, name)| Channel {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    kind,
                })
                .collect(),
        });
    }
    Ok(ChannelListing {
        bot_in_any_guild: true,
        guilds: result,
    })
}

fn fetch_attachment_bytes(url: &str, limit: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let response = Client::builder()
        .user_agent("triblespace-discord/0.2")
        .timeout(ATTACHMENT_TIMEOUT)
        .build()
        .context("build reqwest client")?
        .get(url)
        .send()
        .with_context(|| format!("GET {url}"))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().unwrap_or_default();
        bail!("GET {url} failed: status={status} body={body}");
    }
    let mut bytes = Vec::new();
    response
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .context("read attachment body")?;
    if bytes.len() as u64 > limit {
        bail!("attachment at {url} is larger than {limit} bytes");
    }
    Ok(bytes)
}

fn authorization(token: &str) -> Result<reqwest::header::HeaderValue> {
    let mut header = reqwest::header::HeaderValue::from_str(&format!("Bot {token}"))
        .map_err(|_| anyhow!("invalid Discord credential header"))?;
    header.set_sensitive(true);
    Ok(header)
}

fn build_client() -> Result<Client> {
    Client::builder()
        .user_agent("triblespace-discord/0.2")
        .timeout(Duration::from_secs(30))
        .build()
        .context("build reqwest client")
}

pub(super) fn parse_iso8601(value: &str) -> Result<Inline<NsTAIInterval>> {
    let epoch = Epoch::from_gregorian_str(value)
        .map_err(|error| anyhow!("parse ISO8601 '{value}': {error}"))?;
    Ok(epoch_interval(epoch))
}

fn epoch_interval(epoch: Epoch) -> Inline<NsTAIInterval> {
    (epoch, epoch)
        .try_to_inline()
        .expect("point interval encodes")
}

pub(crate) fn format_interval(interval: Inline<NsTAIInterval>) -> String {
    let (lower, _): (Epoch, Epoch) = interval.try_from_inline().expect("valid TAI interval");
    lower.to_gregorian_str(TimeScale::UTC)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::files::KIND_FILE;

    /// One observation with two contents and two creation times has four
    /// projections. The history says they are alternatives of that one
    /// observation, never four divergent observations.
    #[test]
    fn alternatives_of_one_observation_are_labelled_as_such() {
        use triblespace::core::repo::BlobStoreGet as _;
        let floor = 1553506755164504063_u64;
        let mut fragment = discord_model::utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            discord_model::heard_from(floor),
            "first content",
            None,
            None,
        )
        .unwrap();
        let observation =
            discord_model::select_messages(fragment.facts(), None, None).unwrap()[0].observation;
        fragment += entity! { ExclusiveId::force_ref(&observation) @
            archive::content: "second content",
            metadata::created_at: discord_model::heard_from(floor + (5_000 << 22)),
        };
        let mut staged = fragment.clone();
        let reader = staged.blobs_mut().snapshot().unwrap();
        let selected = discord_model::select_messages(fragment.facts(), None, None).unwrap();
        assert_eq!(selected.len(), 4);
        let messages = selected
            .into_iter()
            .map(|message| {
                let content: anybytes::View<str> = reader.get(message.content).unwrap();
                observed_message(
                    message,
                    None,
                    "author".to_owned(),
                    content.to_string(),
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                    None,
                )
            })
            .collect();
        let mut rendered = String::new();
        super::super::render::history(
            &History {
                channel_id: None,
                messages,
                notes: Vec::new(),
            },
            &mut crate::out::Out::new(&mut |part| {
                if let crate::out::Part::Text { text } = part {
                    rendered.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
        let lines: Vec<&str> = rendered.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.len(), 4, "{rendered}");
        assert!(
            lines.iter().all(|line| !line.contains("DIVERGENT")),
            "{rendered}"
        );
        let labels: BTreeSet<String> = lines
            .iter()
            .filter_map(|line| {
                let start = line.find("[alternative ")?;
                Some(line[start..].split(']').next()?.to_owned())
            })
            .collect();
        assert_eq!(
            labels,
            (1..=4)
                .map(|index| format!("[alternative {index}/4 of one observation {observation:x}"))
                .collect::<BTreeSet<_>>(),
            "{rendered}"
        );
    }
    /// `history` as text, through the same renderer `read` uses.
    fn rendered(messages: Vec<ObservedMessage>) -> String {
        let mut text = String::new();
        super::super::render::history(
            &History {
                channel_id: None,
                messages,
                notes: Vec::new(),
            },
            &mut crate::out::Out::new(&mut |part| {
                if let crate::out::Part::Text { text: line } = part {
                    text.push_str(&line);
                }
                Ok(())
            }),
        )
        .unwrap();
        text
    }

    /// Every message of `fragment` as `read` builds it: content, attachments,
    /// message ids and reply targets resolved from the fragment's own facts
    /// and blobs.
    fn observed(fragment: &Fragment) -> Vec<ObservedMessage> {
        use triblespace::core::repo::BlobStoreGet as _;
        let mut staged = fragment.clone();
        let reader = staged.blobs_mut().snapshot().unwrap();
        discord_model::select_messages(fragment.facts(), None, None)
            .unwrap()
            .into_iter()
            .map(|message| {
                let content: anybytes::View<str> = reader.get(message.content).unwrap();
                let attached = attachment_views(fragment.facts(), &reader, &message.attachments);
                let ids = message_ids_of(fragment.facts(), &reader, message.anchor);
                let replies_to = reply_targets(
                    fragment.facts(),
                    &reader,
                    &discord_model::user_labels(fragment.facts(), &reader).unwrap(),
                    &message.reply_to,
                );
                observed_message(
                    message,
                    None,
                    "author".to_owned(),
                    content.to_string(),
                    attached,
                    ids,
                    replies_to,
                    None,
                )
            })
            .collect()
    }

    /// A message without attachments reads exactly as before: one line.
    #[test]
    fn a_message_without_attachments_renders_one_line() {
        let fragment = discord_model::utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            discord_model::heard_from(1553506755164504063),
            "no attachments here",
            None,
            None,
        )
        .unwrap();
        let messages = observed(&fragment);
        assert!(messages[0].attached.is_empty());
        let text = rendered(messages);
        assert_eq!(text.lines().filter(|l| !l.is_empty()).count(), 1, "{text}");
        // The content itself says "attachments"; what must not appear is an
        // attachment line.
        assert!(
            !text.lines().any(|line| line.starts_with("  attachment ")),
            "{text}"
        );
    }

    /// Two attachments a pull stored: each on its own line, with its name,
    /// its stored content's handle, and the message it came with.
    #[test]
    fn every_attachment_shows_its_name_content_and_message() {
        let channel = "100000000000000014";
        let fragment = build_ingest_fragment(
            &parse_messages(
                vec![message_json(
                    "100000000000000015",
                    channel,
                    "two files",
                    None,
                    json!([
                        {"id": "100000000000000016", "url": "https://cdn.example/a",
                         "filename": "photo.png", "content_type": "image/png", "size": 5},
                        {"id": "100000000000000017", "url": "https://cdn.example/b",
                         "filename": "scan.pdf", "content_type": "application/pdf", "size": 4},
                    ]),
                )],
                channel,
            )
            .unwrap(),
            None,
            None,
            |url, _| {
                Ok(if url.ends_with("/a") {
                    b"image".to_vec()
                } else {
                    b"scan".to_vec()
                })
            },
        )
        .unwrap();
        let messages = observed(&fragment);
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        let handle = |bytes: &[u8]| -> file_capability::ContentHandle {
            bytes.to_vec().to_blob().get_handle()
        };
        let shown: BTreeSet<(Vec<String>, Vec<file_capability::ContentHandle>)> = message
            .attached
            .iter()
            .map(|a| (a.names.clone(), a.contents.clone()))
            .collect();
        assert_eq!(
            shown,
            BTreeSet::from([
                (vec!["photo.png".to_owned()], vec![handle(b"image")]),
                (vec!["scan.pdf".to_owned()], vec![handle(b"scan")]),
            ])
        );
        assert_eq!(message.message_ids, vec!["100000000000000015".to_owned()]);
        let anchor = message.anchor;
        let text = rendered(messages);
        let lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].ends_with(": two files"), "{text}");
        for (name, bytes) in [("photo.png", &b"image"[..]), ("scan.pdf", &b"scan"[..])] {
            let line = lines[1..]
                .iter()
                .find(|line| line.contains(name))
                .unwrap_or_else(|| panic!("no line for {name}: {text}"));
            assert!(line.starts_with("  attachment "), "{text}");
            assert!(
                line.contains(&hex::encode_upper(handle(bytes).raw)),
                "{text}"
            );
            assert!(line.contains("message 100000000000000015"), "{text}");
            assert!(line.contains(&format!("anchor {anchor:x}")), "{text}");
        }
    }

    /// An attachment with no name and no stored file says so, and one that
    /// asserts two names shows both; a message no snowflake names has no
    /// message id, which is said too. Nothing is filled in.
    #[test]
    fn a_missing_name_or_file_is_said_and_divergent_names_are_all_shown() {
        let bare = entity! { _ @ metadata::tag: archive::kind_attachment };
        let bare_id = bare.root().unwrap();
        let mut fragment = discord_model::utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            discord_model::heard_from(1553506755164504063),
            "a voice message",
            None,
            Some(bare_id),
        )
        .unwrap();
        fragment += bare;
        let observation =
            discord_model::select_messages(fragment.facts(), None, None).unwrap()[0].observation;
        let named = entity! { _ @
            metadata::tag: archive::kind_attachment,
            archive::attachment_name: "first.ogg",
        };
        let named_id = named.root().unwrap();
        fragment += named;
        // A second name asserted for the same attachment (two observations
        // disagreeing about it, say): both are shown.
        fragment += entity! { ExclusiveId::force_ref(&named_id) @
            archive::attachment_name: "second.ogg",
        };
        fragment +=
            entity! { ExclusiveId::force_ref(&observation) @ archive::attachment: named_id };
        let messages = observed(&fragment);
        assert_eq!(messages.len(), 1);
        let views: BTreeMap<Id, &AttachmentView> = messages[0]
            .attached
            .iter()
            .map(|a| (a.attachment, a))
            .collect();
        assert_eq!(views.len(), 2);
        assert!(views[&bare_id].names.is_empty() && views[&bare_id].contents.is_empty());
        assert_eq!(
            views[&named_id].names,
            vec!["first.ogg".to_owned(), "second.ogg".to_owned()]
        );
        assert!(views[&named_id].contents.is_empty());
        assert!(messages[0].message_ids.is_empty());
        let text = rendered(messages);
        let bare_line = text
            .lines()
            .find(|line| line.contains(&format!("attachment {bare_id:x}")))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(
            bare_line.contains("(no name); content (no stored content); message (no message id)"),
            "{text}"
        );
        assert!(text.contains("first.ogg / second.ogg"), "{text}");
    }

    /// A name whose text the store cannot give back is shown as unreadable,
    /// with the reason, not as absent and not as a failed read.
    #[test]
    fn an_unreadable_name_is_said_with_its_reason() {
        let ghost: discord_model::TextHandle = "ghost.png".to_owned().to_blob().get_handle();
        let attachment = entity! { _ @
            metadata::tag: archive::kind_attachment,
            archive::attachment_name: ghost,
        };
        let id = attachment.root().unwrap();
        let mut fragment = discord_model::utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            discord_model::heard_from(1553506755164504063),
            "a voice message",
            None,
            Some(id),
        )
        .unwrap();
        fragment += attachment;
        let messages = observed(&fragment);
        let names = &messages[0].attached[0].names;
        assert_eq!(names.len(), 1);
        // "Unreadable", then the whole cause chain: the context this reader
        // adds, and below it whatever the store itself says (for a blob that
        // was never put, that it is not resident in this snapshot).
        assert!(
            names[0].starts_with(&format!(
                "(name {} unreadable: read Discord attachment name blob ",
                hex::encode_upper(ghost.raw)
            )),
            "{names:?}"
        );
        assert!(
            names[0].matches(": ").count() >= 2,
            "a cause below the context: {names:?}"
        );
    }

    /// An attachment whose file entities assert two contents shows both,
    /// sorted, joined on its one line.
    #[test]
    fn several_stored_contents_are_all_shown() {
        let first: file_capability::ContentHandle = b"one".to_vec().to_blob().get_handle();
        let second: file_capability::ContentHandle = b"two".to_vec().to_blob().get_handle();
        let file_one = entity! { _ @ file::content: first };
        let file_two = entity! { _ @ file::content: second };
        let (one, two) = (file_one.root().unwrap(), file_two.root().unwrap());
        let attachment = entity! { _ @
            metadata::tag: archive::kind_attachment,
            archive::attachment_name: "both.bin",
            archive::attachment_file: one,
        };
        let id = attachment.root().unwrap();
        let mut fragment = discord_model::utterance_fragment(
            "100000000000000201",
            "100000000000000400",
            discord_model::heard_from(1553506755164504063),
            "a voice message",
            None,
            Some(id),
        )
        .unwrap();
        fragment += attachment;
        fragment += entity! { ExclusiveId::force_ref(&id) @ archive::attachment_file: two };
        fragment += file_one;
        fragment += file_two;
        let messages = observed(&fragment);
        let mut expected = vec![first, second];
        expected.sort();
        assert_eq!(messages[0].attached[0].contents, expected);
        let text = rendered(messages);
        let joined = expected
            .iter()
            .map(|handle| hex::encode_upper(handle.raw))
            .collect::<Vec<_>>()
            .join(" / ");
        assert!(text.contains(&format!("content {joined};")), "{text}");
    }

    /// Two observations of one message that disagree about its attachment
    /// are two divergent rows, and each row lists its own observation's
    /// attachment, never the other's.
    #[test]
    fn divergent_observations_each_show_their_own_attachment() {
        let channel = "100000000000000014";
        let observation = |filename: &str, bytes: &'static [u8]| {
            build_ingest_fragment(
                &parse_messages(
                    vec![message_json(
                        "100000000000000015",
                        channel,
                        "one message",
                        None,
                        json!([{"id": "100000000000000016", "url": "https://cdn.example/a",
                                "filename": filename, "content_type": "image/png", "size": bytes.len()}]),
                    )],
                    channel,
                )
                .unwrap(),
                None,
                None,
                move |_, _| Ok(bytes.to_vec()),
            )
            .unwrap()
        };
        let mut fragment = observation("left.png", b"left");
        fragment += observation("right.png", b"right");
        let messages = observed(&fragment);
        assert_eq!(messages.len(), 2, "two divergent rows");
        let mut seen: Vec<Vec<String>> = messages
            .iter()
            .map(|message| {
                assert_eq!(
                    message.attached.len(),
                    1,
                    "each row only its own attachment"
                );
                message.attached[0].names.clone()
            })
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [vec!["left.png".to_owned()], vec!["right.png".to_owned()]]
        );
        let text = rendered(messages);
        assert_eq!(text.matches("DIVERGENT").count(), 2, "{text}");
    }

    use std::fs::File;
    use triblespace::prelude::inlineencodings::U256BE;
    fn message_json(
        id: &str,
        channel: &str,
        content: &str,
        edited: Option<&str>,
        attachments: JsonValue,
    ) -> JsonValue {
        json!({
            "id": id,
            "channel_id": channel,
            "content": content,
            "author": {
                "id": "100000000000000010",
                "username": "Ada",
                "global_name": "Ada Lovelace"
            },
            "timestamp": "2026-08-07T08:00:00Z",
            "edited_timestamp": edited,
            "attachments": attachments,
            "referenced_message": null
        })
    }

    fn fresh_storage(directory: &tempfile::TempDir) -> (PathBuf, PathBuf) {
        let pile = directory.path().join("discord.pile");
        let key = directory.path().join("discord.key");
        File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        (pile, key)
    }

    fn test_storage(storage: &crate::storage::Storage) -> DiscordStorage<'_> {
        DiscordStorage { storage }
    }

    /// `discord channels address`: people are named as Relations names
    /// them, the set given replaces the channel's addressees, saying the
    /// same again publishes nothing, and nobody in particular is an
    /// addressing too. A name Relations does not know publishes nothing.
    #[test]
    fn a_channel_is_addressed_to_people_by_their_relations_names() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile.clone(), Some(key));
        let relations = crate::relations::Relations::with_storage(storage.clone());
        let person = |label: &str| {
            relations
                .add(
                    crate::relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                    None,
                    &[],
                )
                .unwrap()
                .person
        };
        let kit = person("kit");
        let nell = person("nell");
        let discord = Discord::with_storage(storage.clone());
        let channel = "100000000000000220";

        let first = discord
            .address_channel(channel, &["kit".to_owned()])
            .unwrap();
        assert!(first.published.is_some());
        assert_eq!(first.addressees, vec![(kit, "kit".to_owned())]);
        let again = discord
            .address_channel(channel, &["KIT".to_owned()])
            .unwrap();
        assert_eq!(again.published, None, "the same addressees again");

        let mut both = vec![(kit, "kit".to_owned()), (nell, "nell".to_owned())];
        both.sort();
        let two = discord
            .address_channel(channel, &["nell".to_owned(), "kit".to_owned()])
            .unwrap();
        assert!(two.published.is_some());
        assert_eq!(two.addressees, both);
        assert_eq!(
            discord.channel_addressing().unwrap().0,
            vec![AddressedChannel {
                channel_id: channel.to_owned(),
                published: None,
                addressees: both,
            }]
        );

        assert!(discord
            .address_channel(channel, &["nobody-by-this-name".to_owned()])
            .is_err());
        let nobody = discord.address_channel(channel, &[]).unwrap();
        assert!(nobody.published.is_some());
        assert_eq!(
            discord.channel_addressing().unwrap().0,
            vec![AddressedChannel {
                channel_id: channel.to_owned(),
                published: None,
                addressees: Vec::new(),
            }]
        );
        assert_eq!(
            discord.address_channel(channel, &[]).unwrap().published,
            None
        );
    }

    #[test]
    fn secrets_auth_resolves_exact_versions_and_rotates_only_by_explicit_revision() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile.clone(), Some(key));
        let operations = Discord::with_storage(storage.clone());
        let secrets = crate::secrets::Secrets::with_storage(storage.clone());
        let first = secrets.add("bot", b"synthetic-first-token").unwrap();
        let revision = operations.auth_set(first).unwrap();
        assert_eq!(operations.auth_set(first).unwrap(), revision);
        assert_eq!(
            operations.token().unwrap().as_str(),
            "synthetic-first-token"
        );
        let second = secrets.add("bot", b"synthetic-second-token").unwrap();
        assert_eq!(
            operations.token().unwrap().as_str(),
            "synthetic-first-token"
        );
        operations.auth_set(second).unwrap();
        assert_eq!(
            operations.auth_status().unwrap().selected().unwrap(),
            second
        );
        let channel = "100000000000000002";
        let sent = operations
            .send_using(
                channel,
                "literal message",
                &[],
                None,
                |token, channel, body, _, _| {
                    assert_eq!(token, "synthetic-second-token");
                    Ok(message_json(
                        "100000000000000001",
                        channel,
                        body,
                        None,
                        json!([]),
                    ))
                },
            )
            .unwrap();
        assert_eq!(sent.channel_id, channel);
        assert!(!format!("{operations:?}").contains("synthetic"));
        storage.close().unwrap();
        let bytes = std::fs::read(pile).unwrap();
        for plaintext in [
            b"synthetic-first-token".as_slice(),
            b"synthetic-second-token".as_slice(),
        ] {
            assert!(!bytes
                .windows(plaintext.len())
                .any(|window| window == plaintext));
        }
    }

    #[test]
    fn missing_forked_unknown_and_wrong_identity_credentials_never_reach_transport() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile.clone(), Some(key));
        let operations = Discord::with_storage(storage.clone());
        let assert_no_post = || {
            let error = operations
                .send_using("1", "body", &[], None, |_, _, _, _, _| {
                    panic!("authentication failure must precede HTTP")
                })
                .unwrap_err();
            assert!(!format!("{error:#}").contains("synthetic-private-token"));
        };
        assert_no_post();
        let missing = ufoid();
        operations
            .storage()
            .publish(
                discord_model::auth_fragment(missing.id, []),
                "fixture".into(),
            )
            .unwrap();
        assert_no_post();

        let secrets = crate::secrets::Secrets::with_storage(storage.clone());
        let secret = secrets.add("bot", b"synthetic-private-token").unwrap();
        let root = operations.auth_set(secret).unwrap();
        let left = discord_model::auth_fragment(secret, [root]);
        let left_id = left.root().unwrap();
        operations
            .storage()
            .publish(left, "fixture".into())
            .unwrap();
        let right = discord_model::auth_fragment(missing.id, [root]);
        let right_id = right.root().unwrap();
        operations
            .storage()
            .publish(right, "fixture".into())
            .unwrap();
        assert_eq!(
            operations.auth_status().unwrap().heads,
            BTreeSet::from([left_id, right_id])
        );
        assert_no_post();
        operations.auth_set(secret).unwrap();
        assert_eq!(
            operations.token().unwrap().as_str(),
            "synthetic-private-token"
        );

        // Resident ciphertext is not sufficient: another signing identity has
        // no recipient envelope. Test the same Secrets opener used by token().
        storage
            .with_store(|store, signer, runtime| {
                let collection = crate::storage::open_secrets_collection_acquiring(
                    store,
                    signer.verifying_key(),
                    runtime,
                )?;
                let snapshot = crate::secrets::storage::snapshot_acquiring(
                    AcquiringReader::new(store.snapshot()?, runtime.clone()),
                    collection,
                )?;
                let stranger = SigningKey::from_bytes(&[0x73; 32]);
                let error = snapshot.open(secret, &stranger).unwrap_err();
                assert!(!format!("{error:#}").contains("synthetic-private-token"));
                Ok(())
            })
            .unwrap();
        storage.close().unwrap();
    }

    #[test]
    fn nonresident_secret_payload_and_invalid_token_fail_without_exposure() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile, Some(key));
        let operations = Discord::with_storage(storage.clone());
        let cold = storage
            .with_store(|store, signer, runtime| {
                let collection = crate::storage::open_secrets_collection_acquiring(
                    store,
                    signer.verifying_key(),
                    runtime,
                )?;
                let sealed = crate::secrets::seal_version(
                    "cold bot",
                    b"synthetic-cold-token",
                    [signer.verifying_key()],
                    crate::clock::point_now()?,
                )?;
                // Keep the immutable facts, but not their encrypted payloads.
                store.commit(
                    collection.source(),
                    signer,
                    sealed.fragment.into_facts().into(),
                )?;
                Ok(sealed.secret)
            })
            .unwrap();
        operations
            .storage()
            .publish(
                discord_model::auth_fragment(cold, []),
                "cold fixture".into(),
            )
            .unwrap();
        let error = operations
            .send_using("1", "body", &[], None, |_, _, _, _, _| {
                panic!("cold auth reached HTTP")
            })
            .unwrap_err();
        assert!(!format!("{error:#}").contains("synthetic-cold-token"));
        let secrets = crate::secrets::Secrets::with_storage(storage.clone());
        let invalid = secrets
            .add("invalid bot", b"synthetic-invalid-token\nheader")
            .unwrap();
        let error = operations.auth_set(invalid).unwrap_err();
        assert!(!format!("{error:#}").contains("synthetic-invalid-token"));
        assert!(
            format!("{:?}", authorization("synthetic-header-token").unwrap()).contains("Sensitive")
        );
        assert!(
            !format!("{:?}", authorization("synthetic-header-token").unwrap())
                .contains("synthetic-header-token")
        );
        storage.close().unwrap();
    }

    #[test]
    fn direct_send_keeps_literal_body_and_returns_the_stored_remote_id() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
        let storage = test_storage(&owner);
        let channel = "100000000000000002";
        let receipt = send_with(
            storage,
            "fixture-token",
            channel,
            "@-",
            &[],
            None,
            |token, actual_channel, body, _, _| {
                assert_eq!(token, "fixture-token");
                assert_eq!(actual_channel, channel);
                assert_eq!(body, "@-");
                Ok(message_json(
                    "100000000000000001",
                    channel,
                    body,
                    None,
                    json!([]),
                ))
            },
            |_, _| unreachable!("text has no attachments"),
        )
        .unwrap();
        assert_eq!(receipt.message_id, "100000000000000001");
        assert_eq!(receipt.channel_id, channel);
        let history = read_history(&storage.view().unwrap(), &ReadOptions::default()).unwrap();
        assert_eq!(history.messages[0].content, "@-");
    }

    #[test]
    fn switched_discord_checks_the_new_author_before_post_and_at_commit() {
        use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile, Some(key.clone()));
        let legacy = test_storage(&owner);
        let old_publisher = legacy.publisher().unwrap();
        let old = legacy
            .publish(
                discord_model::bot_account_fragment("123").unwrap(),
                "old".into(),
            )
            .unwrap();
        assert!(matches!(old, Commit::Legacy(_)));
        std::fs::rename(
            &key,
            key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )
        .unwrap();
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44).unwrap();
        let Author::Keyed(handle) = owner.node_key().unwrap().author() else {
            panic!("expected switched key")
        };
        // The retained key is allowed to read the old route. It must not
        // stand in for the new writer at either boundary.
        let previous = owner
            .clone()
            .with_collections([(DEFAULT_SCOPE_ID, old.collection())].into_iter().collect());
        let stale = test_storage(&previous);
        stale.view().unwrap();
        let refused = send_with(
            stale,
            "fixture",
            "123",
            "test",
            &[],
            None,
            |_, _, _, _, _| panic!("unauthorized post"),
            |_, _| unreachable!(),
        )
        .unwrap_err();
        assert!(
            refused
                .downcast_ref::<crate::storage::KeyedWriteRefused>()
                .is_some(),
            "{refused:#}"
        );
        let denied = stale
            .publish(
                discord_model::bot_account_fragment("234").unwrap(),
                "denied".into(),
            )
            .unwrap_err();
        assert!(
            denied
                .downcast_ref::<crate::storage::KeyedWriteRefused>()
                .is_some(),
            "{denied:#}"
        );

        let current = test_storage(&owner);
        assert_ne!(current.publisher().unwrap(), old_publisher);
        assert_eq!(
            current.publisher().unwrap(),
            discord_model::publisher_id(&handle.raw)
        );
        let sent = send_with(
            current,
            "fixture",
            "123",
            "first",
            &[],
            None,
            |_, channel, body, _, _| Ok(message_json("345", channel, body, None, json!([]))),
            |_, _| unreachable!(),
        )
        .unwrap();
        let second = current
            .with_session(|session| {
                session.commit(
                    discord_model::bot_account_fragment("456")?,
                    "session".into(),
                )
            })
            .unwrap();
        for commit in [sent.commit, second] {
            let Commit::Keyed(record) = commit else {
                panic!("retained key signed")
            };
            assert_eq!(record.public_key(), handle);
            assert_ne!(record.collection(), old.collection());
        }
        let history = read_history(&current.view().unwrap(), &ReadOptions::default()).unwrap();
        assert_eq!(history.messages[0].content, "first");
        let discord = Discord::with_storage(owner.clone());
        assert_eq!(discord.index().unwrap(), [1, 1]);
        send_with(
            current,
            "fixture",
            "123",
            "snowflake",
            &[],
            None,
            |_, channel, body, _, _| Ok(message_json("678", channel, body, None, json!([]))),
            |_, _| unreachable!(),
        )
        .unwrap();
        for literal in [false, true] {
            let found = discord.search(None, "snowflake", literal, 10).unwrap();
            assert!(found.notes.is_empty(), "{:?}", found.notes);
            assert_eq!(found.value.len(), 1);
            assert_eq!(found.value[0].message, "678");
        }
    }

    #[test]
    fn unauthorized_collection_fails_before_remote_post() {
        let directory = tempfile::tempdir().unwrap();
        let (pile_path, key) = fresh_storage(&directory);
        let root = SigningKey::from_bytes(&[0x41; 32]);
        let mut pile = Pile::open(&pile_path).unwrap();
        let collection = pile
            .collection(
                "discord",
                crate::collection_names::private_policy(root.verifying_key()),
            )
            .unwrap();
        pile.close().unwrap();

        let mut posts = 0;
        let result = send_with(
            DiscordStorage {
                storage: &crate::storage::Storage::new(pile_path.clone(), Some(key.clone()))
                    .with_collections(
                        [(DEFAULT_SCOPE_ID, collection.handle())]
                            .into_iter()
                            .collect(),
                    ),
            },
            "unused-token",
            "100000000000000002",
            "must not leave this process",
            &[upload("private.bin", b"private attachment")],
            None,
            |_, _, _, _, _| {
                posts += 1;
                Ok(json!({}))
            },
            |_, _| unreachable!("unauthorized send cannot fetch"),
        );
        let error = result.unwrap_err();
        assert!(error.to_string().contains("WRITE admission"), "{error:#}");
        assert_eq!(posts, 0, "authorization failure must precede HTTP POST");
    }

    fn upload(filename: &str, bytes: &[u8]) -> SendAttachment {
        SendAttachment {
            filename: filename.to_owned(),
            media_type: "application/octet-stream".to_owned(),
            bytes: bytes.to_vec(),
        }
    }

    #[test]
    fn a_send_with_a_mention_policy_carries_it_and_one_without_keeps_the_default() {
        let client = build_client().unwrap();
        let url = "https://discord.invalid/channels/1/messages";
        let body = |mentions: Option<&AllowedMentions>| -> JsonValue {
            let mut request = message_request(
                &client,
                url,
                "fixture",
                "1",
                "<@2> @everyone",
                &[],
                mentions,
                None,
            )
            .unwrap()
            .build()
            .unwrap();
            serde_json::from_slice(request.body_mut().as_mut().unwrap().buffer().unwrap()).unwrap()
        };
        assert_eq!(body(None), json!({"content": "<@2> @everyone"}));
        assert_eq!(
            body(Some(&AllowedMentions::nobody())),
            json!({"content": "<@2> @everyone", "allowed_mentions": {"parse": [], "users": []}})
        );
        assert_eq!(
            body(Some(&AllowedMentions::only(["3".to_owned()])))["allowed_mentions"],
            json!({"parse": [], "users": ["3"]})
        );
        let attachments = [upload("a.bin", b"x")];
        let mut request = message_request(
            &client,
            url,
            "fixture",
            "1",
            "@everyone",
            &attachments,
            Some(&AllowedMentions::nobody()),
            None,
        )
        .unwrap()
        .build()
        .unwrap();
        let rendered =
            String::from_utf8_lossy(request.body_mut().as_mut().unwrap().buffer().unwrap())
                .into_owned();
        assert!(
            rendered.contains(r#""allowed_mentions":{"parse":[],"users":[]}"#),
            "{rendered}"
        );
        assert!(AllowedMentions::only(["not a snowflake".to_owned()])
            .validate()
            .is_err());
    }

    #[test]
    fn send_requests_preserve_text_and_frame_indexed_binary_parts() {
        let client = build_client().unwrap();
        let url = "https://discord.invalid/channels/1/messages";
        let mut text = message_request(&client, url, "fixture", "1", "@-", &[], None, None)
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(text.headers()["content-type"], "application/json");
        assert_eq!(text.headers()["authorization"], "Bot fixture");
        let body: JsonValue =
            serde_json::from_slice(text.body_mut().as_mut().unwrap().buffer().unwrap()).unwrap();
        assert_eq!(body, json!({"content": "@-"}));

        // Duplicate leaf names still have distinct multipart indices.
        let attachments = [
            upload("same.bin", &[0, 255, 10]),
            upload("same.bin", b"second"),
        ];
        for content in ["", "literal @-"] {
            let mut request = message_request(
                &client,
                url,
                "fixture",
                "1",
                content,
                &attachments,
                None,
                None,
            )
            .unwrap()
            .build()
            .unwrap();
            let content_type = request.headers()["content-type"]
                .to_str()
                .unwrap()
                .to_owned();
            let boundary = content_type
                .strip_prefix("multipart/form-data; boundary=")
                .unwrap();
            let body = request.body_mut().as_mut().unwrap().buffer().unwrap();
            assert!(body.ends_with(format!("--{boundary}--\r\n").as_bytes()));
            let rendered = String::from_utf8_lossy(body);
            assert!(rendered.contains("name=\"payload_json\""));
            assert!(
                rendered.contains("Content-Type: application/json")
                    || rendered.contains("content-type: application/json")
            );
            for index in 0..2 {
                assert!(
                    rendered.contains(&format!("name=\"files[{index}]\"; filename=\"same.bin\""))
                );
            }
            let start = rendered.find("{\"attachments\"").unwrap();
            let end = rendered[start..].find("\r\n").unwrap() + start;
            let payload: JsonValue = serde_json::from_str(&rendered[start..end]).unwrap();
            assert_eq!(
                payload["attachments"],
                json!([
                    {"id": 0, "filename": "same.bin"}, {"id": 1, "filename": "same.bin"}
                ])
            );
            if content.is_empty() {
                assert!(payload.get("content").is_none());
            } else {
                assert_eq!(payload["content"], content);
            }
            assert!(body.windows(3).any(|bytes| bytes == [0, 255, 10]));
        }
    }

    #[test]
    fn attachment_send_validates_before_storage_or_transport() {
        let directory = tempfile::tempdir().unwrap();
        // No pile or key exists. Invalid arguments must fail before opening it.
        let operations = Discord::new(directory.path().join("absent"), None);
        for attachments in [
            vec![upload("../escape", b"x")],
            vec![upload("bad\nheader", b"x")],
            vec![upload("x", b""); MAX_SEND_ATTACHMENTS + 1],
            vec![upload("x", &vec![0; MAX_SEND_ATTACHMENT_BYTES + 1])],
            vec![SendAttachment {
                media_type: "not a mime".into(),
                ..upload("x", b"x")
            }],
        ] {
            let error = operations
                .send_using("1", "", &attachments, None, |_, _, _, _, _| {
                    panic!("invalid upload reached transport")
                })
                .unwrap_err();
            assert!(!error.to_string().contains("pile"), "{error:#}");
        }
        assert!(validate_send("1", "   ", &[]).is_err());
        assert!(validate_send("1", &"x".repeat(2001), &[]).is_err());
        assert!(validate_send("1", "", &[upload("empty.txt", b"")]).is_ok());
        assert!(!directory.path().join("absent").exists());
    }

    #[test]
    fn attachment_only_send_retains_the_returned_observation_and_downloaded_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile, Some(key));
        let storage = test_storage(&owner);
        let receipt = send_with(
            storage,
            "fixture",
            "2",
            "",
            &[upload("image.png", b"uploaded")],
            None,
            |_, _, body, attachments, _| {
                assert!(body.is_empty());
                assert_eq!(attachments[0].bytes, b"uploaded");
                Ok(message_json(
                    "1",
                    "2",
                    body,
                    None,
                    json!([{
                        "id": "3", "filename": "image.png", "content_type": "image/png",
                        "size": 8, "url": "https://cdn.discordapp.com/returned"
                    }]),
                ))
            },
            |url, limit| {
                assert_eq!(url, "https://cdn.discordapp.com/returned");
                assert_eq!(limit, MAX_ATTACHMENT_BYTES);
                Ok(b"returned".to_vec())
            },
        )
        .unwrap();
        assert_eq!(receipt.message_id, "1");
        let view = storage.view().unwrap();
        let history = read_history(&view, &ReadOptions::default()).unwrap();
        assert_eq!(history.messages.len(), 1);
        assert!(history.messages[0].content.is_empty());
        let attached = &history.messages[0].attached[0];
        assert_eq!(attached.names, ["image.png"]);
        let bytes = view
            .reader
            .get::<Bytes, RawBytes>(attached.contents[0])
            .unwrap();
        assert_eq!(bytes.as_ref(), b"returned");
    }

    #[test]
    fn post_send_retention_failure_names_remote_message_and_never_posts_twice() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile, Some(key));
        let storage = test_storage(&owner);
        let mut posts = 0;
        let error = send_with(
            storage,
            "fixture",
            "2",
            "",
            &[upload("x", b"x")],
            None,
            |_, _, _, _, _| {
                posts += 1;
                Ok(message_json(
                    "1",
                    "2",
                    "",
                    None,
                    json!([{
                        "id": "3", "filename": "x", "size": 1, "url": "https://cdn.discordapp.com/x"
                    }]),
                ))
            },
            |_, _| bail!("fixture CDN failure"),
        )
        .unwrap_err();
        assert_eq!(posts, 1);
        assert!(
            error
                .to_string()
                .contains("message 1 was sent in channel 2"),
            "{error:#}"
        );
        assert!(
            error
                .to_string()
                .contains("retention failed; do not resend"),
            "{error:#}"
        );
        assert!(
            read_history(&storage.view().unwrap(), &ReadOptions::default())
                .unwrap()
                .messages
                .is_empty()
        );
    }

    /// A message replying to `target`, as Discord returns it: type 19 with
    /// its `message_reference` and the referenced message itself.
    fn reply_json(id: &str, channel: &str, content: &str, target: JsonValue) -> JsonValue {
        let mut reply = message_json(id, channel, content, None, json!([]));
        reply["type"] = json!(19);
        reply["message_reference"] = json!({
            "message_id": target["id"],
            "channel_id": channel,
        });
        reply["referenced_message"] = target;
        reply
    }

    /// Store `payloads` (one channel) as a pull would.
    fn store(storage: DiscordStorage<'_>, channel: &str, payloads: Vec<JsonValue>) {
        let messages = parse_messages(payloads, channel).unwrap();
        let fragment =
            build_ingest_fragment(&messages, None, None, |_, _| unreachable!("no attachments"))
                .unwrap();
        storage
            .publish(fragment, "fixture messages".to_owned())
            .unwrap();
    }

    /// A reply asks Discord for one in the request itself: the text body and
    /// the multipart payload both carry `message_reference` naming the target
    /// and the channel, and saying the send fails rather than posting a
    /// non-reply should the target be gone. A send that is no reply carries
    /// none.
    #[test]
    fn a_reply_request_carries_its_message_reference() {
        let client = build_client().unwrap();
        let url = "https://discord.invalid/channels/1/messages";
        let reference = json!({
            "message_id": "5",
            "channel_id": "1",
            "fail_if_not_exists": true,
        });
        let body = |reply_to: Option<&str>| -> JsonValue {
            let mut request =
                message_request(&client, url, "fixture", "1", "yes", &[], None, reply_to)
                    .unwrap()
                    .build()
                    .unwrap();
            serde_json::from_slice(request.body_mut().as_mut().unwrap().buffer().unwrap()).unwrap()
        };
        assert_eq!(
            body(Some("5")),
            json!({"content": "yes", "message_reference": reference})
        );
        assert_eq!(body(None), json!({"content": "yes"}));
        let attachments = [upload("a.bin", b"x")];
        let mut request = message_request(
            &client,
            url,
            "fixture",
            "1",
            "",
            &attachments,
            None,
            Some("5"),
        )
        .unwrap()
        .build()
        .unwrap();
        let rendered =
            String::from_utf8_lossy(request.body_mut().as_mut().unwrap().buffer().unwrap())
                .into_owned();
        let start = rendered.find("{\"attachments\"").unwrap();
        let end = rendered[start..].find("\r\n").unwrap() + start;
        let payload: JsonValue = serde_json::from_str(&rendered[start..end]).unwrap();
        assert_eq!(payload["message_reference"], reference, "{rendered}");
        assert!(
            message_request(&client, url, "fixture", "1", "yes", &[], None, Some("05")).is_err()
        );
    }

    /// A reply send names its target to the transport, and what Discord
    /// returns is stored as intake stores a reply: with `archive::reply_to`,
    /// so the send reads back as a reply to the stored target.
    #[test]
    fn a_reply_send_posts_its_target_and_reads_back_as_a_reply() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile, Some(key));
        let storage = test_storage(&owner);
        let channel = "100000000000000002";
        let target = message_json(
            "100000000000000005",
            channel,
            "the   question\nasked here",
            None,
            json!([]),
        );
        store(storage, channel, vec![target.clone()]);
        let mut posted = Vec::new();
        let receipt = send_with(
            storage,
            "fixture",
            channel,
            "the answer",
            &[],
            Some("100000000000000005"),
            |_, actual_channel, body, _, reply_to| {
                posted.push(reply_to.map(str::to_owned));
                Ok(reply_json(
                    "100000000000000006",
                    actual_channel,
                    body,
                    target.clone(),
                ))
            },
            |_, _| unreachable!("text has no attachments"),
        )
        .unwrap();
        assert_eq!(posted, [Some("100000000000000005".to_owned())]);
        assert_eq!(
            receipt.reply,
            ReplyRelation::Reply("100000000000000005".to_owned())
        );
        assert_eq!(
            receipt.requested_reply_to.as_deref(),
            Some("100000000000000005")
        );
        let history = read_history(&storage.view().unwrap(), &ReadOptions::default()).unwrap();
        let reply = history
            .messages
            .iter()
            .find(|message| message.content == "the answer")
            .unwrap();
        assert_eq!(reply.message_ids, ["100000000000000006"]);
        assert_eq!(reply.replies_to.len(), 1);
        assert_eq!(reply.replies_to[0].message_ids, ["100000000000000005"]);
        assert_eq!(
            reply.replies_to[0].quotes,
            [ReplyQuote {
                author: "Ada Lovelace".to_owned(),
                snippet: "the question asked here".to_owned(),
            }]
        );
        let text = rendered(history.messages);
        assert!(
            text.contains(
                " id=100000000000000006 Ada Lovelace (reply to id=100000000000000005 by Ada \
                 Lovelace: \"the question asked here\"): the answer"
            ),
            "{text}"
        );
        assert!(
            text.contains(" id=100000000000000005 Ada Lovelace: the   question"),
            "{text}"
        );
    }

    /// A reply target this channel does not hold is refused before anything
    /// is posted: one never stored, one stored in another channel, and an id
    /// that is no Discord id. Nothing is posted as an ordinary message.
    #[test]
    fn an_unknown_reply_target_is_refused_before_any_post() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile, Some(key));
        let storage = test_storage(&owner);
        let channel = "100000000000000002";
        let elsewhere = "100000000000000003";
        store(
            storage,
            elsewhere,
            vec![message_json(
                "100000000000000007",
                elsewhere,
                "over there",
                None,
                json!([]),
            )],
        );
        let mut posts = 0;
        for (target, says) in [
            ("100000000000000005", "not stored in channel"),
            ("100000000000000007", "not stored in channel"),
            ("0100", "invalid message id to reply to"),
        ] {
            let error = send_with(
                storage,
                "fixture",
                channel,
                "a reply",
                &[],
                Some(target),
                |_, _, _, _, _| {
                    posts += 1;
                    Ok(json!({}))
                },
                |_, _| unreachable!("nothing is fetched"),
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains(says), "{target}: {error:#}");
        }
        assert_eq!(posts, 0, "a refused reply must precede the HTTP POST");
        assert!(
            read_history(&storage.view().unwrap(), &ReadOptions::default())
                .unwrap()
                .messages
                .iter()
                .all(|message| message.content != "a reply")
        );
    }

    /// A reply whose target is stored shows the target's id, author and the
    /// start of its text; one whose target is not stored shows the target's
    /// id and says so, and the read goes on.
    #[test]
    fn a_reply_reads_its_target_stored_or_not() {
        let channel = "100000000000000002";
        let long = "x".repeat(REPLY_SNIPPET_CHARS + 10);
        let stored = message_json("100000000000000005", channel, &long, None, json!([]));
        let gone = json!({"id": "100000000000000004"});
        let messages = parse_messages(
            vec![
                stored.clone(),
                reply_json("100000000000000006", channel, "to the stored", stored),
                reply_json("100000000000000008", channel, "to the absent", gone),
            ],
            channel,
        )
        .unwrap();
        let fragment =
            build_ingest_fragment(&messages, None, None, |_, _| unreachable!("no attachments"))
                .unwrap();
        let text = rendered(observed(&fragment));
        let cut = format!("{}…", "x".repeat(REPLY_SNIPPET_CHARS));
        assert!(
            text.contains(&format!(
                " id=100000000000000006 author (reply to id=100000000000000005 by Ada \
                 Lovelace: \"{cut}\"): to the stored"
            )),
            "{text}"
        );
        assert!(
            text.contains(
                " id=100000000000000008 author (reply to id=100000000000000004, not stored \
                 here): to the absent"
            ),
            "{text}"
        );
    }

    /// What `parse_messages` reads a message of `kind` with these reference
    /// fields as replying to. A field given as `None` is left out of the
    /// payload entirely, which Discord distinguishes from null.
    fn replies_to_of(
        kind: u64,
        reference: Option<JsonValue>,
        referenced: Option<JsonValue>,
    ) -> ReplyRelation {
        let channel = "100000000000000002";
        let mut payload = message_json("100000000000000006", channel, "x", None, json!([]));
        payload["type"] = json!(kind);
        payload
            .as_object_mut()
            .unwrap()
            .remove("referenced_message");
        if let Some(reference) = reference {
            payload["message_reference"] = reference;
        }
        if let Some(referenced) = referenced {
            payload["referenced_message"] = referenced;
        }
        parse_messages(vec![payload], channel)
            .expect("an unreadable reply relation never refuses the message")
            .remove(0)
            .reply
    }

    /// A reply is read from its `message_reference`: the target is there
    /// whether Discord embedded the referenced message, left it out, or
    /// sent null for it (deleted), and an embedded one only corroborates.
    #[test]
    fn a_reply_is_read_from_its_message_reference() {
        let target = "100000000000000005";
        let reference = json!({"message_id": target, "channel_id": "100000000000000002"});
        let embedded = json!({"id": target});
        for (case, referenced) in [
            ("embedded", Some(embedded.clone())),
            ("absent", None),
            ("null", Some(JsonValue::Null)),
        ] {
            assert_eq!(
                replies_to_of(19, Some(reference.clone()), referenced),
                ReplyRelation::Reply(target.to_owned()),
                "{case}"
            );
        }
        // An explicit DEFAULT reference type is the unset one.
        let mut typed = reference.clone();
        typed["type"] = json!(0);
        assert_eq!(
            replies_to_of(19, Some(typed), None),
            ReplyRelation::Reply(target.to_owned())
        );
        // A REPLY without a reference (absent or null) is a reply whose
        // target cannot be read, and the embedded message is never a
        // fallback for it.
        for (case, reference) in [("absent", None), ("null", Some(JsonValue::Null))] {
            for referenced in [None, Some(embedded.clone())] {
                assert_eq!(
                    replies_to_of(19, reference.clone(), referenced.clone()),
                    ReplyRelation::Unreadable(
                        "it is a REPLY without a message_reference".to_owned()
                    ),
                    "{case}, embedded {referenced:?}"
                );
            }
        }
    }

    /// A REPLY whose relation cannot be read is said to be unreadable, with
    /// why, and the message itself still parses: a reference and an
    /// embedded message that disagree, a malformed reference, an invalid
    /// target id, and a reference that names no message.
    #[test]
    fn an_unreadable_reply_relation_is_said_and_never_refuses_the_message() {
        let target = "100000000000000005";
        let reference = json!({"message_id": target, "channel_id": "100000000000000002"});
        for (case, reference, referenced, says) in [
            (
                "contradiction",
                reference.clone(),
                Some(json!({"id": "100000000000000004"})),
                "its message_reference names 100000000000000005 but its referenced_message \
                 is 100000000000000004",
            ),
            (
                "malformed",
                json!({"message_id": 5}),
                None,
                "malformed message_reference",
            ),
            (
                "invalid id",
                json!({"message_id": "05"}),
                None,
                "invalid reply target id '05'",
            ),
            (
                "no target",
                json!({"channel_id": "100000000000000002"}),
                None,
                "names no message_id",
            ),
        ] {
            match replies_to_of(19, Some(reference), referenced) {
                ReplyRelation::Unreadable(reason) => {
                    assert!(reason.contains(says), "{case}: {reason}")
                }
                other => panic!("{case}: {other:?}"),
            }
        }
    }

    /// Only a message of type REPLY with a reply-type reference replies. A
    /// forward, a pin notice, a crosspost and a thread starter carry
    /// references too, and none of them is a reply.
    #[test]
    fn a_reference_that_is_no_reply_is_not_read_as_one() {
        let target = "100000000000000005";
        let reference = json!({"message_id": target, "channel_id": "100000000000000002"});
        let mut forward = reference.clone();
        forward["type"] = json!(1);
        for (case, kind, reference, referenced) in [
            // A forward: a default message with a FORWARD reference.
            ("forward", 0, forward.clone(), None),
            // The reference type alone also says no: a FORWARD reference on
            // a REPLY-typed message is not a reply.
            ("forward reference on a reply", 19, forward, None),
            // CHANNEL_PINNED_MESSAGE, with its DEFAULT reference.
            ("pin notice", 6, reference.clone(), None),
            // A crosspost: a default message with a DEFAULT reference.
            ("crosspost", 0, reference.clone(), None),
            // THREAD_STARTER_MESSAGE, which Discord embeds the message for.
            ("thread starter", 21, reference, Some(json!({"id": target}))),
        ] {
            assert_eq!(
                replies_to_of(kind, Some(reference), referenced),
                ReplyRelation::NotReply,
                "{case}"
            );
        }
    }

    /// A reply whose returned message embeds no referenced message (left
    /// out, or null) is still stored and reported as the reply it is: the
    /// target comes from the reference Discord returned.
    #[test]
    fn a_reply_send_without_an_embedded_target_is_still_stored_as_one() {
        let channel = "100000000000000002";
        let target = message_json("100000000000000005", channel, "first", None, json!([]));
        for (index, embedded) in [None, Some(JsonValue::Null)].into_iter().enumerate() {
            let directory = tempfile::tempdir().unwrap();
            let (pile, key) = fresh_storage(&directory);
            let owner = crate::storage::Storage::new(pile, Some(key));
            let storage = test_storage(&owner);
            store(storage, channel, vec![target.clone()]);
            let receipt = send_with(
                storage,
                "fixture",
                channel,
                "second",
                &[],
                Some("100000000000000005"),
                |_, actual_channel, body, _, _| {
                    let mut reply =
                        reply_json("100000000000000006", actual_channel, body, target.clone());
                    match &embedded {
                        None => {
                            reply.as_object_mut().unwrap().remove("referenced_message");
                        }
                        Some(value) => reply["referenced_message"] = value.clone(),
                    }
                    Ok(reply)
                },
                |_, _| unreachable!("text has no attachments"),
            )
            .unwrap();
            assert_eq!(
                receipt.reply,
                ReplyRelation::Reply("100000000000000005".to_owned()),
                "case {index}"
            );
            let mut sent = String::new();
            super::super::render::sent(
                &receipt,
                &mut crate::out::Out::new(&mut |part| {
                    if let crate::out::Part::Text { text } = part {
                        sent.push_str(&text);
                    }
                    Ok(())
                }),
            )
            .unwrap();
            assert!(
                sent.trim_end()
                    .ends_with(" as a reply to 100000000000000005"),
                "case {index}: {sent}"
            );
            let history = read_history(&storage.view().unwrap(), &ReadOptions::default()).unwrap();
            let reply = history
                .messages
                .iter()
                .find(|message| message.content == "second")
                .unwrap();
            assert_eq!(
                reply.replies_to[0].message_ids,
                ["100000000000000005"],
                "case {index}"
            );
        }
    }

    /// Text a renderer writes, as one string.
    fn text_of(render: impl FnOnce(&mut crate::out::Out<'_>) -> Result<()>) -> String {
        let mut text = String::new();
        render(&mut crate::out::Out::new(&mut |part| {
            if let crate::out::Part::Text { text: line } = part {
                text.push_str(&line);
            }
            Ok(())
        }))
        .unwrap();
        text
    }

    /// Discord as one fixed newest page, which is all a first pull reads.
    struct OnePage(Vec<JsonValue>);
    impl Source for OnePage {
        fn page(&mut self, _: &str, request: PageRequest) -> Result<Vec<JsonValue>> {
            assert_eq!(request.after, None, "a first pull reads one newest page");
            Ok(self.0.clone())
        }
        fn message(&mut self, _: &str, _: u64) -> Result<Option<JsonValue>> {
            unreachable!("nothing is fetched by id")
        }
        fn attachment(&mut self, _: &str, _: u64) -> Result<Vec<u8>> {
            unreachable!("no attachments")
        }
    }

    /// One message with an unreadable reply relation never holds back the
    /// batch it came in: a pull stores every message, a malformed reference
    /// and a contradictory one without a reply target, a good reply with its
    /// own, and says which two were stored without one, and why.
    #[test]
    fn a_pull_stores_a_batch_whose_reply_relations_are_partly_unreadable() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let discord = Discord::new(pile, Some(key));
        let channel = "100000000000000002";
        let target = message_json("100000000000000005", channel, "first", None, json!([]));
        let mut malformed = reply_json("100000000000000006", channel, "malformed", target.clone());
        malformed["message_reference"] = json!({"message_id": 5});
        let mut contradictory = reply_json(
            "100000000000000007",
            channel,
            "contradictory",
            target.clone(),
        );
        contradictory["referenced_message"] = json!({"id": "100000000000000004"});
        let good = reply_json("100000000000000008", channel, "good", target.clone());
        // Newest first, as Discord pages.
        let mut source = OnePage(vec![good, contradictory, malformed, target]);
        let receipt = discord.pull_channel(channel, None, &mut source).unwrap();
        assert_eq!(receipt.observations, 4);
        assert!(receipt.commit.is_some());
        let unreadable: Vec<(&str, &str)> = receipt
            .unreadable_replies
            .iter()
            .map(|reply| (reply.message_id.as_str(), reply.reason.as_str()))
            .collect();
        assert_eq!(unreadable.len(), 2, "{unreadable:?}");
        assert_eq!(unreadable[0].0, "100000000000000006");
        assert!(unreadable[0].1.contains("malformed message_reference"));
        assert_eq!(unreadable[1].0, "100000000000000007");
        assert!(unreadable[1]
            .1
            .contains("its referenced_message is 100000000000000004"));
        let said = text_of(|out| super::super::render::channel_receipt(&receipt, out));
        assert!(
            said.contains(&format!(
                "  ! {channel}: message 100000000000000006 stored without its reply relation, \
                 which is unreadable (malformed message_reference"
            )),
            "{said}"
        );
        assert!(
            said.contains("message 100000000000000007 stored without"),
            "{said}"
        );

        let history = discord
            .read(ReadOptions {
                limit: 0,
                ..ReadOptions::default()
            })
            .unwrap();
        let replies = |content: &str| {
            history
                .messages
                .iter()
                .find(|message| message.content == content)
                .unwrap_or_else(|| panic!("{content} was not stored"))
                .replies_to
                .iter()
                .map(|target| target.message_ids.clone())
                .collect::<Vec<_>>()
        };
        assert!(replies("malformed").is_empty());
        assert!(replies("contradictory").is_empty());
        assert_eq!(replies("good"), [["100000000000000005"]]);
        assert!(replies("first").is_empty());
    }

    /// A send whose returned message carries a contradictory reply relation
    /// is still retained, and its receipt says the relation was unreadable,
    /// with why, never that Discord named nothing.
    #[test]
    fn a_send_with_an_unreadable_reply_relation_says_so() {
        let channel = "100000000000000002";
        let target = message_json("100000000000000005", channel, "first", None, json!([]));
        for (case, says) in [
            (
                "contradictory",
                "its message_reference names 100000000000000005 but",
            ),
            ("no reference", "it is a REPLY without a message_reference"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (pile, key) = fresh_storage(&directory);
            let owner = crate::storage::Storage::new(pile, Some(key));
            let storage = test_storage(&owner);
            store(storage, channel, vec![target.clone()]);
            let receipt = send_with(
                storage,
                "fixture",
                channel,
                "second",
                &[],
                Some("100000000000000005"),
                |_, actual_channel, body, _, _| {
                    let mut reply =
                        reply_json("100000000000000006", actual_channel, body, target.clone());
                    match case {
                        "contradictory" => {
                            reply["referenced_message"] = json!({"id": "100000000000000004"})
                        }
                        _ => {
                            reply.as_object_mut().unwrap().remove("message_reference");
                        }
                    }
                    Ok(reply)
                },
                |_, _| unreachable!("text has no attachments"),
            )
            .unwrap();
            assert!(
                matches!(&receipt.reply, ReplyRelation::Unreadable(reason) if reason.contains(says)),
                "{case}: {:?}",
                receipt.reply
            );
            let sent = text_of(|out| super::super::render::sent(&receipt, out));
            assert!(
                sent.contains(&format!(
                    "asked to reply to 100000000000000005, but the reply relation in Discord's \
                     returned message is unreadable ({says}"
                )),
                "{case}: {sent}"
            );
            assert!(!sent.contains("names nothing"), "{case}: {sent}");
            let history = read_history(&storage.view().unwrap(), &ReadOptions::default()).unwrap();
            let second = history
                .messages
                .iter()
                .find(|message| message.content == "second")
                .unwrap();
            assert!(second.replies_to.is_empty(), "{case}");
        }
    }

    #[test]
    fn replayed_payload_has_identical_intrinsic_observation() {
        let payload = message_json(
            "100000000000000001",
            "100000000000000002",
            "hello",
            None,
            json!([]),
        );
        let first = parse_messages(vec![payload.clone()], "100000000000000002").unwrap();
        let second = parse_messages(vec![payload], "100000000000000002").unwrap();
        let interval =
            discord_model::CoverageInterval::new(100000000000000000, 100000000000000001, true)
                .unwrap();
        let first = build_ingest_fragment(&first, Some(interval), None, |_, _| {
            unreachable!("no attachments")
        })
        .unwrap();
        let second = build_ingest_fragment(&second, Some(interval), None, |_, _| {
            unreachable!("no attachments")
        })
        .unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn volatile_payload_and_profile_changes_do_not_fork_message_semantics() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
        let storage = test_storage(&owner);
        let channel = "100000000000000004";
        let first = message_json(
            "100000000000000003",
            channel,
            "stable meaning",
            None,
            json!([]),
        );
        let mut second = first.clone();
        second["pinned"] = json!(true);
        second["reactions"] = json!([{"count": 42, "emoji": {"name": "✨"}}]);
        second["author"]["global_name"] = json!("Countess Lovelace");
        let messages = parse_messages(vec![first, second], channel).unwrap();
        storage
            .publish(
                build_ingest_fragment(&messages, None, None, |_, _| unreachable!("no attachments"))
                    .unwrap(),
                "volatile replay".to_owned(),
            )
            .unwrap();
        let view = storage.view().unwrap();
        let selected = discord_model::select_messages(
            &view.facts,
            Some(
                discord_model::channel_fragment(channel)
                    .unwrap()
                    .root()
                    .unwrap(),
            ),
            None,
        )
        .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].variant_count, 1);
        let observations = find!(
            observation: Id,
            pattern!(&view.facts, [{
                ?observation @
                metadata::tag: archive::kind_message,
                discord::message: _?anchor,
            }])
        )
        .collect::<BTreeSet<_>>();
        assert_eq!(observations.len(), 1);

        let users = find!(
            user: Id,
            pattern!(&view.facts, [{
                ?user @ metadata::tag: discord::kind_user
            }])
        )
        .collect::<BTreeSet<_>>();
        let profiles = find!(
            profile: Id,
            pattern!(&view.facts, [{
                ?profile @ metadata::tag: discord::kind_user_profile
            }])
        )
        .collect::<BTreeSet<_>>();
        assert_eq!(users.len(), 1);
        assert_eq!(profiles.len(), 2);
        let label = discord_model::user_labels(&view.facts, &view.reader)
            .unwrap()
            .remove(users.first().unwrap())
            .unwrap();
        assert!(label.contains("Ada Lovelace"));
        assert!(label.contains("Countess Lovelace"));
    }

    /// Only a 404 carrying Discord's Unknown Message code says a message
    /// does not exist; a missing permission, an unknown channel, a rate limit
    /// or an answer that is not Discord's error object do not.
    #[test]
    fn only_unknown_message_says_a_message_is_gone() {
        assert!(unknown_message(
            404,
            r#"{"message": "Unknown Message", "code": 10008}"#
        ));
        for (status, body) in [
            (403, r#"{"message": "Missing Permissions", "code": 50013}"#),
            (403, r#"{"message": "Missing Access", "code": 50001}"#),
            (404, r#"{"message": "Unknown Channel", "code": 10003}"#),
            (404, "<html>not found</html>"),
            (404, ""),
            (
                429,
                r#"{"message": "You are being rate limited.", "code": 0}"#,
            ),
            (500, r#"{"message": "Unknown Message", "code": 10008}"#),
        ] {
            assert!(!unknown_message(status, body), "{status} {body}");
        }
    }

    #[test]
    fn refreshed_signed_attachment_urls_are_retryable_transport_only() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
        let storage = test_storage(&owner);
        let channel = "100000000000000006";
        let mut old = message_json(
            "100000000000000005",
            channel,
            "with file",
            None,
            json!([{
                "id": "100000000000000007",
                "url": "https://cdn.example/a-expired.bin?ex=old&hm=old",
                "filename": "folder/file.bin",
                "content_type": "application/octet-stream"
            }]),
        );
        let mut refreshed = old.clone();
        refreshed["attachments"][0]["url"] = json!("https://cdn.example/b-fresh.bin?ex=new&hm=new");
        // A volatile field changes too; neither change belongs to message
        // semantics.
        old["pinned"] = json!(false);
        refreshed["pinned"] = json!(true);

        let old_fragment = build_ingest_fragment(
            &parse_messages(vec![old.clone()], channel).unwrap(),
            None,
            None,
            |_, _| Ok(b"bytes".to_vec()),
        )
        .unwrap();
        let refreshed_fragment = build_ingest_fragment(
            &parse_messages(vec![refreshed.clone()], channel).unwrap(),
            None,
            None,
            |_, _| Ok(b"bytes".to_vec()),
        )
        .unwrap();
        assert_eq!(old_fragment, refreshed_fragment);

        let messages = parse_messages(vec![old, refreshed], channel).unwrap();
        let mut attempts = Vec::new();
        let fragment = build_ingest_fragment(&messages, None, None, |url, _| {
            attempts.push(url.to_owned());
            if url.contains("expired") {
                bail!("expired signature");
            }
            Ok(b"bytes".to_vec())
        })
        .unwrap();
        assert_eq!(attempts.len(), 2);
        storage
            .publish(fragment, "refreshed attachment URL".to_owned())
            .unwrap();
        let view = storage.view().unwrap();
        assert_eq!(
            discord_model::select_messages(&view.facts, None, None)
                .unwrap()
                .len(),
            1
        );
        let attachments = find!(
            attachment: Id,
            pattern!(&view.facts, [{
                ?attachment @ metadata::tag: archive::kind_attachment
            }])
        )
        .collect::<BTreeSet<_>>();
        assert_eq!(attachments.len(), 1);
        assert!(exists!(pattern!(&view.facts, [{
            _?file @ metadata::tag: &KIND_FILE
        }])));
    }

    #[test]
    fn attachment_failure_cannot_publish_coverage() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
        let storage = test_storage(&owner);
        let channel = "100000000000000009";
        let payload = message_json(
            "100000000000000008",
            channel,
            "with file",
            None,
            json!([{
                "id": "100000000000000010",
                "url": "https://cdn.example/file.bin",
                "filename": "file.bin",
                "content_type": "application/octet-stream"
            }]),
        );
        let messages = parse_messages(vec![payload], channel).unwrap();
        let interval =
            discord_model::CoverageInterval::new(100000000000000007, 100000000000000008, true)
                .unwrap();
        assert!(
            build_ingest_fragment(&messages, Some(interval), None, |_, _| bail!("offline"))
                .is_err()
        );
        assert!(storage.view().unwrap().facts.iter().next().is_none());

        let fragment =
            build_ingest_fragment(
                &messages,
                Some(interval),
                None,
                |_, _| Ok(b"bytes".to_vec()),
            )
            .unwrap();
        storage
            .publish(fragment, "complete test page".to_owned())
            .unwrap();
        let view = storage.view().unwrap();
        let channel_id = discord_model::channel_fragment(channel)
            .unwrap()
            .root()
            .unwrap();
        assert_eq!(
            discord_model::channel_coverage(&view.facts, channel_id)
                .unwrap()
                .unwrap()
                .through_inclusive,
            100000000000000008
        );
    }

    /// One channel as Discord pages it: `after` gives the `limit` ids right
    /// after it, `before` the `limit` right before it, neither the newest
    /// `limit`; every page newest first.
    fn discord_page(available: &[u64], request: PageRequest) -> Vec<JsonValue> {
        let mut ids = available
            .iter()
            .copied()
            .filter(|id| request.after.is_none_or(|after| *id > after))
            .filter(|id| request.before.is_none_or(|before| *id < before))
            .collect::<Vec<_>>();
        ids.sort_unstable();
        let limit = request.limit as usize;
        let ids = if request.after.is_some() {
            ids.into_iter().take(limit).collect::<Vec<_>>()
        } else {
            ids.split_off(ids.len().saturating_sub(limit))
        };
        ids.into_iter()
            .rev()
            .map(|id| json!({"id": id.to_string()}))
            .collect()
    }

    #[test]
    fn forward_pagination_closes_a_gap_page_by_page() {
        let frontier = 100_000_u64;
        let available = ((frontier - 100)..=(frontier + 250)).collect::<Vec<_>>();
        let mut requests = Vec::new();
        let batch = fetch_complete_forward(Some(frontier), false, 100, |request| {
            requests.push(request);
            Ok(discord_page(&available, request))
        })
        .unwrap();
        let ingested = payload_ids(&batch.payloads)
            .unwrap()
            .into_iter()
            .collect::<BTreeSet<_>>();
        assert_eq!(ingested, ((frontier + 1)..=(frontier + 250)).collect());
        assert_eq!(
            batch.coverage,
            Some(discord_model::CoverageInterval::new(frontier, frontier + 250, false).unwrap())
        );
        assert!(!batch.more);
        let afters = requests
            .iter()
            .map(|request| request.after)
            .collect::<Vec<_>>();
        assert_eq!(
            afters,
            [Some(frontier), Some(frontier + 100), Some(frontier + 200)]
        );

        // Nothing new: no interval.
        let batch = fetch_complete_forward(Some(frontier + 250), false, 100, |request| {
            Ok(discord_page(&available, request))
        })
        .unwrap();
        assert!(batch.payloads.is_empty() && batch.coverage.is_none());
    }

    #[test]
    fn a_gap_longer_than_the_page_budget_is_closed_by_the_next_pull() {
        let frontier = 100_000_u64;
        let gap = 100 * FORWARD_PAGES as u64 + 30;
        let available = ((frontier + 1)..=(frontier + gap)).collect::<Vec<_>>();
        let first = fetch_complete_forward(Some(frontier), false, 100, |request| {
            Ok(discord_page(&available, request))
        })
        .unwrap();
        let reached = frontier + 100 * FORWARD_PAGES as u64;
        assert_eq!(first.payloads.len(), 100 * FORWARD_PAGES);
        assert_eq!(
            first.coverage,
            Some(discord_model::CoverageInterval::new(frontier, reached, false).unwrap())
        );
        assert!(first.more);
        let second = fetch_complete_forward(Some(reached), false, 100, |request| {
            Ok(discord_page(&available, request))
        })
        .unwrap();
        assert_eq!(second.payloads.len(), 30);
        assert!(!second.more);
    }

    #[test]
    fn first_page_is_an_explicit_bounded_baseline() {
        let available = (1_u64..=150).collect::<Vec<_>>();
        let batch = fetch_complete_forward(None, true, 100, |request| {
            Ok(discord_page(&available, request))
        })
        .unwrap();
        assert_eq!(batch.payloads.len(), 100);
        assert_eq!(
            batch.coverage,
            Some(discord_model::CoverageInterval::new(50, 150, true).unwrap())
        );

        // A floor instead: the baseline begins there, and reads forward.
        let batch = fetch_complete_forward(Some(120), true, 100, |request| {
            Ok(discord_page(&available, request))
        })
        .unwrap();
        assert_eq!(batch.payloads.len(), 30);
        assert_eq!(
            batch.coverage,
            Some(discord_model::CoverageInterval::new(120, 150, true).unwrap())
        );
    }

    #[test]
    fn the_attachment_limit_admits_discords_largest_upload() {
        // Discord's largest upload is 500 MB; JP's 96,926,748-byte zip was
        // recorded by name and size under the old 25 MiB limit.
        assert_eq!(MAX_ATTACHMENT_BYTES, 512 * 1024 * 1024);
        assert!(MAX_ATTACHMENT_BYTES >= 500_000_000);
        assert!(MAX_ATTACHMENT_BYTES >= 96_926_748);
    }

    #[test]
    fn a_large_attachment_is_recorded_without_its_bytes() {
        let channel = "100000000000000011";
        let payload = |url: &str| {
            message_json(
                "100000000000000012",
                channel,
                "a long video",
                None,
                json!([{
                    "id": "100000000000000013", "url": url, "filename": "video.mp4",
                    "content_type": "video/mp4", "size": MAX_ATTACHMENT_BYTES + 1
                }]),
            )
        };
        // Never downloaded, and the same whichever URL it came with.
        let never = |_: &str, _: u64| -> Result<Vec<u8>> { unreachable!("not downloaded") };
        let first = build_ingest_fragment(
            &parse_messages(vec![payload("https://cdn.example/a")], channel).unwrap(),
            None,
            None,
            never,
        )
        .unwrap();
        let second = build_ingest_fragment(
            &parse_messages(vec![payload("https://cdn.example/b")], channel).unwrap(),
            None,
            None,
            never,
        )
        .unwrap();
        assert_eq!(first, second);
        let recorded = find!(
            (attachment: Id, size: Inline<U256BE>),
            pattern!(&first, [{
                ?attachment @
                metadata::tag: archive::kind_attachment,
                archive::attachment_size_bytes: ?size,
            }])
        )
        .collect::<Vec<_>>();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            u64::try_from_inline(&recorded[0].1).unwrap(),
            MAX_ATTACHMENT_BYTES + 1
        );
        assert!(!exists!(pattern!(&first, [{
            _?attachment @ archive::attachment_file: _?file
        }])));

        // A malformed content type does not hold the message back either.
        let mut odd = payload("https://cdn.example/c");
        odd["attachments"][0]["size"] = json!(5);
        odd["attachments"][0]["content_type"] = json!("not a media type");
        build_ingest_fragment(
            &parse_messages(vec![odd], channel).unwrap(),
            None,
            None,
            |_, _| Ok(b"bytes".to_vec()),
        )
        .unwrap();
    }

    /// An attachment an earlier pull stored is not downloaded again, and the
    /// new observation still carries it whole: a reader that has only the
    /// new one (a replica it reached first) names the attachment and its
    /// stored content, exactly as after a download.
    #[test]
    fn a_stored_attachment_is_rebuilt_from_its_bytes_so_every_observation_names_it() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
        let storage = test_storage(&owner);
        let channel = "100000000000000014";
        let payload = |url: &str, content: &str, edited: Option<&str>| {
            message_json(
                "100000000000000015",
                channel,
                content,
                edited,
                json!([{
                    "id": "100000000000000016", "url": url, "filename": "photo.png",
                    "content_type": "image/png", "size": 5
                }]),
            )
        };
        let downloaded = build_ingest_fragment(
            &parse_messages(
                vec![payload("https://cdn.example/a", "a photo", None)],
                channel,
            )
            .unwrap(),
            None,
            None,
            |_, _| Ok(b"image".to_vec()),
        )
        .unwrap();
        storage
            .publish(downloaded.clone(), "downloaded".to_owned())
            .unwrap();
        let view = storage.view().unwrap();
        let rebuilt = build_ingest_fragment(
            &parse_messages(
                vec![payload("https://cdn.example/b", "a photo", None)],
                channel,
            )
            .unwrap(),
            None,
            Some(&view),
            |_, _| unreachable!("already stored"),
        )
        .unwrap();
        // The same observation, attachment and file a download gives.
        assert_eq!(rebuilt, downloaded);

        // An edit observed later, alone, is just as complete: orient's
        // attachment join finds the name and the stored content in it.
        let edit = payload(
            "https://cdn.example/c",
            "a photo, edited",
            Some("2026-08-07T09:00:00Z"),
        );
        let edited = build_ingest_fragment(
            &parse_messages(vec![edit.clone()], channel).unwrap(),
            None,
            Some(&view),
            |_, _| unreachable!("already stored"),
        )
        .unwrap();
        assert_eq!(
            edited,
            build_ingest_fragment(
                &parse_messages(vec![edit], channel).unwrap(),
                None,
                None,
                |_, _| Ok(b"image".to_vec()),
            )
            .unwrap()
        );
        let photo: file_capability::ContentHandle = b"image".to_vec().to_blob().get_handle();
        let named = find!(
            (name: discord_model::TextHandle, content: file_capability::ContentHandle),
            pattern!(&edited, [
                {
                    _?observation @
                    metadata::tag: archive::kind_message,
                    archive::attachment: _?attachment,
                },
                { _?attachment @ archive::attachment_name: ?name },
                {
                    _?attachment @ archive::attachment_file: _?file
                },
                { _?file @ file::content: ?content },
            ])
        )
        .collect::<Vec<_>>();
        let photo_name: discord_model::TextHandle = "photo.png".to_owned().to_blob().get_handle();
        assert_eq!(named, [(photo_name, photo)]);
        assert!(edited
            .blobs()
            .clone()
            .snapshot()
            .unwrap()
            .get::<Bytes, RawBytes>(photo)
            .is_ok());

        // A replica that has the edit before the first observation.
        let replica_directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&replica_directory);
        let owner = crate::storage::Storage::new(pile, Some(key));
        let replica = test_storage(&owner);
        replica.publish(edited, "edit first".to_owned()).unwrap();
        let history = read_history(&replica.view().unwrap(), &ReadOptions::default()).unwrap();
        assert_eq!(history.messages.len(), 1);
        assert_eq!(history.messages[0].content, "a photo, edited");
        assert_eq!(history.messages[0].attachments.len(), 1);
    }

    #[test]
    fn system_notices_are_marked_and_written_messages_are_not() {
        let channel = "100000000000000017";
        let mut pinned = message_json("100000000000000018", channel, "", None, json!([]));
        pinned["type"] = json!(6);
        let mut reply = message_json("100000000000000019", channel, "yes", None, json!([]));
        reply["type"] = json!(19);
        let plain = message_json("100000000000000020", channel, "hi", None, json!([]));
        let fragment = build_ingest_fragment(
            &parse_messages(vec![pinned, reply, plain], channel).unwrap(),
            None,
            None,
            |_, _| unreachable!("no attachments"),
        )
        .unwrap();
        let notices = find!(
            anchor: Id,
            pattern!(&fragment, [{
                _?notice @
                metadata::tag: discord::kind_system_notice,
                discord::message: ?anchor,
            }])
        )
        .collect::<Vec<_>>();
        let pinned_anchor = discord_model::message_anchor_fragment("100000000000000018")
            .unwrap()
            .root()
            .unwrap();
        assert_eq!(notices, [pinned_anchor]);
    }

    #[test]
    fn latest_official_edit_wins_and_divergent_maxima_are_exposed() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let owner = crate::storage::Storage::new(pile.clone(), Some(key.clone()));
        let storage = test_storage(&owner);
        let channel = "100000000000000007";
        let original = message_json("100000000000000008", channel, "original", None, json!([]));
        let edited = message_json(
            "100000000000000008",
            channel,
            "edited",
            Some("2026-08-07T09:00:00Z"),
            json!([]),
        );
        let messages = parse_messages(vec![original, edited], channel).unwrap();
        storage
            .publish(
                build_ingest_fragment(&messages, None, None, |_, _| unreachable!("no attachments"))
                    .unwrap(),
                "original and edit".to_owned(),
            )
            .unwrap();
        let view = storage.view().unwrap();
        let channel_id = discord_model::channel_fragment(channel)
            .unwrap()
            .root()
            .unwrap();
        let rows = discord_model::select_messages(&view.facts, Some(channel_id), None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            discord_model::read_text(&view.reader, rows[0].content, "content").unwrap(),
            "edited"
        );

        let divergent = message_json(
            "100000000000000008",
            channel,
            "different at same edit time",
            Some("2026-08-07T09:00:00Z"),
            json!([]),
        );
        let messages = parse_messages(vec![divergent], channel).unwrap();
        storage
            .publish(
                build_ingest_fragment(&messages, None, None, |_, _| unreachable!("no attachments"))
                    .unwrap(),
                "divergent edit".to_owned(),
            )
            .unwrap();
        let view = storage.view().unwrap();
        let rows = discord_model::select_messages(&view.facts, Some(channel_id), None).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.variant_count == 2));
        let contents = rows
            .iter()
            .map(|row| discord_model::read_text(&view.reader, row.content, "content").unwrap())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            contents,
            BTreeSet::from([
                "different at same edit time".to_owned(),
                "edited".to_owned(),
            ])
        );
    }

    #[test]
    fn malformed_locally_supplied_ids_are_rejected() {
        assert!(discord_model::validate_snowflake("01").is_err());
        assert!(discord_model::validate_snowflake("not-an-id").is_err());
        assert!(discord_model::validate_snowflake("18446744073709551616").is_err());
    }

    /// The Discord collection of a fresh test pile, opened as intake opens it.
    fn discord_collection(storage: &crate::storage::Storage) -> Collection<SimpleArchive> {
        test_storage(storage)
            .with_session(|session| Ok(session.collection))
            .unwrap()
    }

    /// Two valid bot credentials, the newer binding stranded on another
    /// host: `auth status` answers over what is here and names the gap, but
    /// choosing the token to post with refuses rather than posting as the
    /// previous bot.
    #[test]
    fn a_stranded_newer_auth_binding_never_selects_the_previous_token() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile, Some(key));
        let operations = Discord::with_storage(storage.clone());
        let secrets = crate::secrets::Secrets::with_storage(storage.clone());
        let first = secrets.add("bot", b"synthetic-first-token").unwrap();
        let revision = operations.auth_set(first).unwrap();
        assert_eq!(
            operations.token().unwrap().as_str(),
            "synthetic-first-token"
        );
        let second = secrets.add("bot", b"synthetic-second-token").unwrap();
        let collection = discord_collection(&storage);
        let away = storage
            .with_pile(|pile, signer| {
                crate::storage::residual_fixture::strand(
                    pile,
                    collection,
                    signer,
                    discord_model::auth_fragment(second, [revision]),
                )
            })
            .unwrap();
        let away_hex = hex::encode(away.raw);

        let (status, notes) = operations.auth_status_read().unwrap();
        assert_eq!(status.selected().unwrap(), first);
        assert!(
            notes.iter().any(|note| note.contains(&away_hex)),
            "{notes:?}"
        );
        let error = operations.token().unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .is_some(),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains("synthetic-first-token"));
    }

    /// A foundation that arrived here, bytes and all, and that this host's
    /// key has not attached yet: what another host's gateway writes looks
    /// like this here until upkeep takes it up. Its handle.
    fn arrive(
        storage: &crate::storage::Storage,
        fragment: Fragment,
    ) -> Inline<triblespace::core::inline::encodings::hash::Handle<SimpleArchive>> {
        // A read over what is here: what arrived before stays unattached.
        let collection = test_storage(storage)
            .with_session_read(|session| Ok(session.collection))
            .unwrap();
        storage
            .with_pile(|pile, signer| {
                let commit = pile.commit(collection, signer, fragment)?;
                Ok(triblespace::core::inline::encodings::hash::Handle::<
                    SimpleArchive,
                >::from_hash(commit.data()))
            })
            .unwrap()
    }

    /// 15 December 2026 (goal 9f560d75): replies to JP were refused before
    /// posting, on sky and on the Mac, because one Discord line from
    /// another host had arrived but was not attached here yet. Choosing the
    /// bot takes up what arrived first, then reads as strictly as before:
    /// the reply posts, with the bound bot.
    #[test]
    fn an_arrived_unattached_message_line_never_refuses_a_send() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile, Some(key));
        let operations = Discord::with_storage(storage.clone());
        let secrets = crate::secrets::Secrets::with_storage(storage.clone());
        let bot = secrets.add("bot", b"synthetic-bot-token").unwrap();
        operations.auth_set(bot).unwrap();
        let channel = "100000000000000703";
        let messages = parse_messages(
            vec![message_json(
                "100000000000000730",
                channel,
                "a line from another host",
                None,
                json!([]),
            )],
            channel,
        )
        .unwrap();
        let line = build_ingest_fragment(&messages, None, None, |_, _| {
            unreachable!("no attachment to download")
        })
        .unwrap();
        let arrived = hex::encode(arrive(&storage, line).raw);
        // The live shape: an ordinary read names it as not loaded.
        let (_, notes) = operations.auth_status_read().unwrap();
        assert!(
            notes.iter().any(|note| note.contains(&arrived)),
            "{notes:?}"
        );

        let sent = operations
            .send_using(
                channel,
                "reply",
                &[],
                Some("100000000000000730"),
                |token, channel, body, _, _| {
                    assert_eq!(token, "synthetic-bot-token");
                    let mut reply =
                        message_json("100000000000000731", channel, body, None, json!([]));
                    reply["message_reference"] =
                        json!({ "message_id": "100000000000000730", "channel_id": channel });
                    Ok(reply)
                },
            )
            .unwrap();
        assert_eq!(sent.message_id, "100000000000000731");
        let (_, notes) = operations.auth_status_read().unwrap();
        assert!(notes.is_empty(), "{notes:?}");

        // Every strict session takes up first: the voice path's look for
        // unsettled say requests does not stall on the next arrived line.
        let later = parse_messages(
            vec![message_json(
                "100000000000000732",
                channel,
                "another line from another host",
                None,
                json!([]),
            )],
            channel,
        )
        .unwrap();
        arrive(
            &storage,
            build_ingest_fragment(&later, None, None, |_, _| {
                unreachable!("no attachment to download")
            })
            .unwrap(),
        );
        assert!(operations
            .unsettled_speech(&discord_model::SayPlace::channel(channel))
            .unwrap()
            .is_empty());
    }

    /// Sol's 27 November property, for a newer binding that has arrived
    /// but is not attached yet: it is taken up and posted with, never
    /// passed over for the previous bot's still-valid token.
    #[test]
    fn an_arrived_unattached_newer_binding_is_the_one_posted_with() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile, Some(key));
        let operations = Discord::with_storage(storage.clone());
        let secrets = crate::secrets::Secrets::with_storage(storage.clone());
        let first = secrets.add("bot", b"synthetic-first-token").unwrap();
        let revision = operations.auth_set(first).unwrap();
        let second = secrets.add("bot", b"synthetic-second-token").unwrap();
        let arrived =
            hex::encode(arrive(&storage, discord_model::auth_fragment(second, [revision])).raw);
        let (status, notes) = operations.auth_status_read().unwrap();
        assert_eq!(status.selected().unwrap(), first);
        assert!(
            notes.iter().any(|note| note.contains(&arrived)),
            "{notes:?}"
        );

        // A caller that only reads, listing channels, takes nothing up: it
        // refuses at the token choice, before any HTTP, and the binding is
        // as unattached afterwards as before (Sol's review of 3eabdd76).
        let refused = operations.token_stored().unwrap_err();
        assert!(
            format!("{refused:#}").contains("read maintained Discord fact collection"),
            "{refused:#}"
        );
        let (status, notes) = operations.auth_status_read().unwrap();
        assert_eq!(status.selected().unwrap(), first);
        assert!(
            notes.iter().any(|note| note.contains(&arrived)),
            "{notes:?}"
        );

        assert_eq!(
            operations.token().unwrap().as_str(),
            "synthetic-second-token"
        );
    }

    /// Measurement for goal 9f560d75, not a gate (run with --ignored): what
    /// taking up arrived foundations costs a send, on a Discord collection
    /// of `JANOJ_LINES` lines (default 35,000, about sky's), each its own
    /// commit, carried and attached once as the maintenance daemon leaves
    /// it. Prints medians of `JANOJ_REPS` runs (default 7) for: today's
    /// strict read alone, the upkeep alone, `token()`, and a whole send
    /// through a fake transport; then the same with three lines arrived
    /// and not attached.
    #[test]
    #[ignore]
    fn measure_send_take_up_on_a_sky_sized_collection() {
        use std::time::Instant;
        let lines: u64 = std::env::var("JANOJ_LINES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(35_000);
        let reps: usize = std::env::var("JANOJ_REPS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(7);
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile.clone(), Some(key));
        let operations = Discord::with_storage(storage.clone());
        let secrets = crate::secrets::Secrets::with_storage(storage.clone());
        let bot = secrets.add("bot", b"synthetic-bot-token").unwrap();
        operations.auth_set(bot).unwrap();
        let channel = "100000000000000704";
        let line = |n: u64| {
            let id = (100000000000100000_u64 + n).to_string();
            let messages = parse_messages(
                vec![message_json(
                    &id,
                    channel,
                    &format!("line {n}"),
                    None,
                    json!([]),
                )],
                channel,
            )
            .unwrap();
            build_ingest_fragment(&messages, None, None, |_, _| unreachable!()).unwrap()
        };
        let collection = discord_collection(&storage);
        let started = Instant::now();
        storage
            .with_pile(|pile, signer| {
                for n in 0..lines {
                    pile.commit(collection, signer, line(n))?;
                }
                Ok(())
            })
            .unwrap();
        eprintln!("fixture: {lines} commits in {:?}", started.elapsed());
        let started = Instant::now();
        storage
            .with_store(|store, signer, runtime| {
                runtime
                    .block_on(crate::storage::maintain_downstream(
                        store, collection, signer,
                    ))
                    .map(drop)
            })
            .unwrap();
        eprintln!("fixture: maintained in {:?}", started.elapsed());
        // Sky's collection also has its word and trigram search covers
        // attached and maintained, so a strict session's upkeep feeds them
        // too.
        let started = Instant::now();
        let docs = crate::discord::index::index(&storage).unwrap();
        eprintln!(
            "fixture: search covers maintained in {:?}, docs {docs:?}",
            started.elapsed()
        );
        let (_, notes) = operations.auth_status_read().unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        eprintln!("pile {} bytes", std::fs::metadata(&pile).unwrap().len());

        let median = |label: &str, mut run: Box<dyn FnMut() -> Duration + '_>| {
            let mut times: Vec<Duration> = (0..reps).map(|_| run()).collect();
            times.sort();
            eprintln!(
                "{label}: median {:?} (min {:?}, max {:?}, n={reps})",
                times[reps / 2],
                times[0],
                times[reps - 1]
            );
        };
        let timed = |work: &dyn Fn()| {
            let started = Instant::now();
            work();
            started.elapsed()
        };
        let strict_read = || {
            operations
                .storage()
                .with_session(|session| discord_model::auth_status(&session.facts).selected())
                .unwrap();
        };
        let read_session = || {
            operations
                .storage()
                .with_session_read(|session| Ok(drop(session.facts.clone())))
                .unwrap()
        };
        let token = || drop(operations.token().unwrap());
        let mut sent = 0_u64;
        let mut send = || {
            sent += 1;
            let id = (100000000000900000_u64 + sent).to_string();
            let started = Instant::now();
            operations
                .send_using(channel, "reply", &[], None, |_, channel, body, _, _| {
                    Ok(message_json(&id, channel, body, None, json!([])))
                })
                .unwrap();
            started.elapsed()
        };
        let store_entry = || storage.with_store(|_, _, _| Ok(())).unwrap();
        let open = || {
            let discord = operations.storage();
            storage
                .with_authored(|writer, runtime| discord.open_collection(writer, runtime).map(drop))
                .unwrap()
        };
        eprintln!("-- nothing arrived");
        median("store entry alone", Box::new(|| timed(&store_entry)));
        median("open the collection alone", Box::new(|| timed(&open)));
        median(
            "strict session (take up, then read)",
            Box::new(|| timed(&strict_read)),
        );
        median(
            "read session (no take up)",
            Box::new(|| timed(&read_session)),
        );
        median("token()", Box::new(|| timed(&token)));
        median("whole send", Box::new(&mut send));

        eprintln!("-- three lines arrived, not attached, before each run");
        let mut arrived = 0_u64;
        let mut arrive_three = || {
            for _ in 0..3 {
                arrived += 1;
                arrive(&storage, line(lines + arrived));
            }
        };
        median(
            "token()",
            Box::new(|| {
                arrive_three();
                timed(&token)
            }),
        );
        median(
            "whole send",
            Box::new(|| {
                arrive_three();
                send()
            }),
        );
    }

    /// 26 November 2026: five foundations written on another host stranded
    /// there, and every Discord write and read refused for five hours. An
    /// append reads nothing; a read answers over what is here and names
    /// what it could not load; only replaying an unsettled say request,
    /// which absence would turn into speaking twice, still refuses.
    #[test]
    fn intake_and_reads_go_on_while_a_foundation_is_away() {
        use crate::storage::IncompleteAttachedRead;
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::new(pile, Some(key));
        let discord = Discord::with_storage(storage.clone());
        let channel = "100000000000000701";
        let floor = 100000000000000700;
        let message = |id: &str, content: &str| message_json(id, channel, content, None, json!([]));
        discord
            .observe(
                message("100000000000000710", "before"),
                floor,
                &mut OnePage(vec![]),
            )
            .unwrap();
        let collection = discord_collection(&storage);
        let away = storage
            .with_pile(|pile, signer| {
                crate::storage::residual_fixture::strand(
                    pile,
                    collection,
                    signer,
                    discord_model::bot_account_fragment("100000000000000799")?,
                )
            })
            .unwrap();
        let away_hex = hex::encode(away.raw);

        // (a) Every append is stored.
        discord
            .observe(
                message("100000000000000711", "during"),
                floor,
                &mut OnePage(vec![]),
            )
            .unwrap();
        discord.record_bot_account("100000000000000798").unwrap();
        let request = discord
            .request_speech(
                &discord_model::SayPlace::channel(channel),
                "Hello.",
                &crate::voice::options::SpeechOptions::default(),
                Some("ada"),
            )
            .unwrap();
        discord
            .record_speech(request, discord_model::SayOutcome::Started)
            .unwrap();

        // (b) A read shows what is here and says what is not.
        let history = discord
            .read(ReadOptions {
                channel_id: Some(channel.to_owned()),
                limit: 0,
                ..ReadOptions::default()
            })
            .unwrap();
        let contents: Vec<&str> = history
            .messages
            .iter()
            .map(|m| m.content.as_str())
            .collect();
        assert!(
            contents.contains(&"before") && contents.contains(&"during"),
            "{contents:?}"
        );
        assert_eq!(history.notes.len(), 1, "{:?}", history.notes);
        assert!(history.notes[0].contains(&away_hex), "{:?}", history.notes);
        let mut notes = Vec::new();
        super::super::render::history(
            &history,
            &mut crate::out::Out::new(&mut |part| {
                if let crate::out::Part::Note { text } = part {
                    notes.push(text);
                }
                Ok(())
            }),
        )
        .unwrap();
        assert_eq!(notes, history.notes);
        let receipt = discord
            .pull_channel(
                channel,
                None,
                &mut OnePage(vec![message("100000000000000712", "pulled")]),
            )
            .unwrap();
        assert!(receipt.commit.is_some());
        assert!(
            receipt.notes.iter().any(|note| note.contains(&away_hex)),
            "{:?}",
            receipt.notes
        );
        let (_, notes) = discord.auth_status_read().unwrap();
        assert!(
            notes.iter().any(|note| note.contains(&away_hex)),
            "{notes:?}"
        );
        let (_, notes) = discord.channel_addressing().unwrap();
        assert!(
            notes.iter().any(|note| note.contains(&away_hex)),
            "{notes:?}"
        );
        // Bytes not found while a foundation is away may be there.
        let error = discord
            .attachment_bytes("100000000000000790", "voice-message.ogg")
            .unwrap_err();
        assert!(
            error.downcast_ref::<IncompleteAttachedRead>().is_some(),
            "{error:#}"
        );

        // (d) Absence would replay a request that may have been spoken.
        let error = discord
            .unsettled_speech(&discord_model::SayPlace::channel(channel))
            .unwrap_err();
        let incomplete = error.downcast_ref::<IncompleteAttachedRead>().unwrap();
        assert_eq!(incomplete.unread.members().collect::<Vec<_>>(), vec![away]);
    }

    /// The bot user of the `discord live` that applies periods in the tests.
    const PUBLISHER: &str = "100000000000000900";

    fn minutes_from(now: Epoch, minutes: i64) -> Epoch {
        now + hifitime::Duration::from_seconds(60.0 * minutes as f64)
    }

    fn spoken(channel: u64, user: u64, start: Epoch, text: &str) -> Utterance {
        Utterance {
            channel,
            user,
            start_ms: start.to_unix_milliseconds() as u64,
            transcript: text.to_owned(),
            wav: Vec::new(),
            attachment: None,
            speaker: None,
        }
    }

    fn half(channel: u64, user: u64, start: Epoch, heard: Epoch, text: &str) -> Sentence {
        Sentence {
            channel,
            user,
            start_ms: start.to_unix_milliseconds() as u64,
            heard_ms: heard.to_unix_milliseconds() as u64,
            text: text.to_owned(),
            speaker: None,
        }
    }

    /// Every line of `tag` in `facts`, by its text, with whom it names.
    fn lines_tagged(discord: &Discord, tag: Id) -> BTreeMap<String, BTreeSet<Id>> {
        let view = discord.storage().view().unwrap();
        find!(
            (line: Id, content: discord_model::TextHandle),
            pattern!(&view.facts, [{
                ?line @ metadata::tag: &tag, archive::content: ?content,
            }])
        )
        .map(|(line, content)| {
            let text = discord_model::read_text(&view.reader, content, "content").unwrap();
            let whom = find!(
                recipient: Id,
                pattern!(&view.facts, [{ line @ discord::addressee: ?recipient }])
            )
            .collect();
            (text, whom)
        })
        .collect()
    }

    /// A request by `requester` in `channel` from `from` to `to` minutes,
    /// applied by [`PUBLISHER`], writing with `discord`'s key, at `applied`
    /// minutes when given.
    fn requested(
        discord: &Discord,
        now: Epoch,
        channel: u64,
        requester: Id,
        (from, to): (i64, i64),
        applied: Option<i64>,
    ) -> Id {
        let (request, period) = discord_model::exclusive_request_fragment(
            &channel.to_string(),
            requester,
            minutes_from(now, from),
            minutes_from(now, to),
        )
        .unwrap();
        discord
            .storage()
            .publish(request, "request".to_owned())
            .unwrap();
        if let Some(at) = applied {
            let (fragment, _) = discord_model::exclusive_applied_fragment(
                period,
                PUBLISHER,
                discord.storage().publisher().unwrap(),
                minutes_from(now, at),
            )
            .unwrap();
            discord
                .storage()
                .publish(fragment, "applied".to_owned())
                .unwrap();
        }
        period
    }

    fn scratch_discord(directory: &tempfile::TempDir) -> Discord {
        let (pile, key) = fresh_storage(directory);
        Discord::with_storage(crate::storage::Storage::new(pile, Some(key)))
    }

    /// `discord live` publishes what it hears, half-hears and sees in a voice
    /// channel during an applied exclusive period as notifying the requester
    /// only, each line stamped with this publisher's id. A line that began in
    /// the period but is published after the end spans a change of holder
    /// (held, then shared): it is withheld, an exclusive line naming nobody.
    /// One that began after the end (taken as no earlier than when the end
    /// was written) is shared again, as is everything in another channel. An
    /// exclusive line carries no `archive::kind_message` or
    /// `kind_heard_sentence`, so an older reader never takes it for an
    /// ordinary one.
    #[test]
    fn discord_live_publishes_an_exclusive_period_for_its_requester_only() {
        let directory = tempfile::tempdir().unwrap();
        let discord = scratch_discord(&directory);
        let (voice, other, floor) = (100000000000000801u64, 100000000000000802u64, 1u64 << 60);
        let speaker = 100000000000000811;
        let kit = Id::new([7; 16]).unwrap();
        let now = crate::clock::now().unwrap();
        let at = |m| minutes_from(now, m);
        let period = requested(&discord, now, voice, kit, (-60, 60), Some(-55));
        discord
            .observe_utterance(&spoken(other, speaker, at(-30), "another channel"), floor)
            .unwrap();
        discord
            .observe_presence(
                &PresenceChange {
                    channel: voice,
                    user: speaker,
                    name: None,
                    presence: discord_model::Presence::Joined,
                    seen_ms: at(-35).to_unix_milliseconds() as u64,
                },
                floor,
            )
            .unwrap();
        discord
            .observe_sentence(
                &half(voice, speaker, at(-25), at(-24), "half in the period"),
                floor,
            )
            .unwrap();
        // Ended by a record written at -20 minutes with an end before that:
        // the period ends at -20, not earlier.
        let (end_record, _) =
            discord_model::exclusive_end_fragment([period], at(-20), at(-50)).unwrap();
        discord
            .storage()
            .publish(end_record, "end".to_owned())
            .unwrap();
        discord
            .observe_utterance(
                &spoken(voice, speaker, at(-30), "began in the period"),
                floor,
            )
            .unwrap();
        discord
            .observe_utterance(
                &spoken(voice, speaker, at(-10), "began after the end"),
                floor,
            )
            .unwrap();

        let facts = discord.storage().view().unwrap().facts;
        let periods = discord_model::exclusive_periods(&facts);
        assert_eq!(periods.len(), 1);
        assert_eq!(
            periods[0].end,
            at(-20).to_tai_duration().total_nanoseconds(),
            "an end record ends a period no earlier than when it was written"
        );
        let exclusive = lines_tagged(&discord, discord::kind_exclusive_message);
        let plain = lines_tagged(&discord, archive::kind_message);
        let only = BTreeSet::from([kit]);
        assert_eq!(
            exclusive.get("began in the period"),
            Some(&BTreeSet::new()),
            "published after the end: withheld, never shared"
        );
        assert_eq!(exclusive.get(""), Some(&only), "the join in the period");
        let view = discord.storage().view().unwrap();
        let publisher = discord.storage().publisher().unwrap();
        for tag in [
            discord::kind_exclusive_message,
            discord::kind_exclusive_sentence,
        ] {
            for line in find!(
                line: Id,
                pattern!(&view.facts, [{ ?line @ metadata::tag: &tag }])
            ) {
                let stamped: Vec<Id> = find!(
                    p: Id,
                    pattern!(&view.facts, [{ line @ discord::publisher: ?p }])
                )
                .collect();
                assert_eq!(stamped, vec![publisher], "each line names its publisher");
            }
        }
        assert_eq!(
            lines_tagged(&discord, discord::kind_exclusive_sentence).get("half in the period"),
            Some(&only)
        );
        assert!(lines_tagged(&discord, discord::kind_heard_sentence).is_empty());
        assert!(plain.contains_key("another channel"));
        assert!(plain.contains_key("began after the end"));
        for text in ["began in the period", ""] {
            assert!(
                !plain.contains_key(text),
                "{text:?} is not an ordinary message too"
            );
        }
        // discord read still reads every line.
        let history = discord.read(ReadOptions::default()).unwrap();
        let read: Vec<String> = history.messages.iter().map(|m| m.content.clone()).collect();
        for text in ["began in the period", "began after the end"] {
            assert!(read.iter().any(|line| line == text), "{read:?}");
        }
        assert_eq!(
            discord.exclusive_voice_periods().unwrap().0[0].lines,
            2,
            "a join and a sentence were published for the period"
        );
    }

    /// A request is pending until a `discord live` applies it: nothing is
    /// called active, and what is said meanwhile is shared. Applied, it is
    /// active, by which publisher and since when, and what is said then is
    /// the requester's.
    #[test]
    fn a_request_is_pending_until_discord_live_applies_it() {
        let directory = tempfile::tempdir().unwrap();
        let discord = scratch_discord(&directory);
        let (voice, floor, speaker) = (100000000000000804u64, 1u64 << 60, 100000000000000811);
        let kit = Id::new([7; 16]).unwrap();
        let now = crate::clock::now().unwrap();
        let period = requested(&discord, now, voice, kit, (-5, 60), None);
        let (status, _) = discord.exclusive_voice_periods().unwrap();
        assert_eq!(status[0].applied, None);
        let text = exclusive_status_text(&status);
        assert!(
            text.contains("requested: ") && text.contains("pending"),
            "{text}"
        );
        assert!(!text.to_lowercase().contains("active"), "{text}");
        discord
            .observe_utterance(
                &spoken(voice, speaker, minutes_from(now, -1), "while pending"),
                floor,
            )
            .unwrap();
        assert!(lines_tagged(&discord, archive::kind_message).contains_key("while pending"));

        assert_eq!(
            discord
                .apply_exclusive_voice(&voice.to_string(), PUBLISHER)
                .unwrap(),
            Some(period)
        );
        assert_eq!(
            discord
                .apply_exclusive_voice(&voice.to_string(), PUBLISHER)
                .unwrap(),
            None,
            "applied once"
        );
        let (status, _) = discord.exclusive_voice_periods().unwrap();
        let (_, by) = status[0].applied.clone().expect("applied");
        assert_eq!(by, vec![PUBLISHER.to_owned()]);
        assert!(
            exclusive_status_text(&status).contains("active: "),
            "{}",
            exclusive_status_text(&status)
        );
        let after = crate::clock::now().unwrap() + hifitime::Duration::from_seconds(1.0);
        discord
            .observe_utterance(&spoken(voice, speaker, after, "once applied"), floor)
            .unwrap();
        assert_eq!(
            lines_tagged(&discord, discord::kind_exclusive_message).get("once applied"),
            Some(&BTreeSet::from([kit]))
        );
    }

    fn exclusive_status_text(periods: &[ExclusiveVoice]) -> String {
        let mut text = String::new();
        {
            let mut collect = |part| {
                if let crate::out::Part::Text { text: line } = part {
                    text.push_str(&line);
                }
                Ok(())
            };
            let mut out = crate::out::Out::new(&mut collect);
            super::super::render::exclusive_voice(periods, &[], None, &mut out).unwrap();
        }
        text
    }

    /// One holder at a time: while kit's period stands in a channel, nell's
    /// request there is refused; and when two requests race in from two
    /// hosts, the publisher applies the first only, so the second never
    /// joins the audience.
    #[test]
    fn a_second_requester_waits_while_a_holder_stands() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile.clone(), Some(key));
        let relations = crate::relations::Relations::with_storage(storage.clone());
        let person = |label: &str| {
            relations
                .add(
                    crate::relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                    None,
                    &[],
                )
                .unwrap()
                .person
        };
        let kit = person("kit");
        let nell = person("nell");
        let discord = Discord::with_storage(storage.clone());
        let channel = "100000000000000805";
        let in_an_hour = crate::clock::now().unwrap() + hifitime::Duration::from_seconds(3600.0);
        discord
            .request_exclusive_voice(channel, "kit", in_an_hour)
            .unwrap();
        let refused = discord
            .request_exclusive_voice(channel, "nell", in_an_hour)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("one holder at a time"), "{refused}");
        let again = discord
            .request_exclusive_voice(channel, "kit", in_an_hour)
            .unwrap_err()
            .to_string();
        assert!(again.contains("end it first"), "{again}");

        // Two requests that raced in from two hosts.
        let raced = "100000000000000806";
        let now = crate::clock::now().unwrap();
        let first = requested(&discord, now, raced.parse().unwrap(), kit, (-2, 60), None);
        let second = requested(&discord, now, raced.parse().unwrap(), nell, (-1, 60), None);
        assert_eq!(
            discord.apply_exclusive_voice(raced, PUBLISHER).unwrap(),
            Some(first)
        );
        assert_eq!(
            discord.apply_exclusive_voice(raced, PUBLISHER).unwrap(),
            None
        );
        let after = crate::clock::now().unwrap() + hifitime::Duration::from_seconds(1.0);
        discord
            .observe_utterance(
                &spoken(raced.parse().unwrap(), 100000000000000811, after, "for kit"),
                1 << 60,
            )
            .unwrap();
        assert_eq!(
            lines_tagged(&discord, discord::kind_exclusive_message).get("for kit"),
            Some(&BTreeSet::from([kit]))
        );
        let (status, _) = discord.exclusive_voice_periods().unwrap();
        let second = status
            .iter()
            .find(|period| period.period == second)
            .unwrap();
        assert_eq!(second.applied, None, "the second stays pending");
    }

    /// An utterance that began before nell's period was applied (her request
    /// came mid-sentence) is withheld: never hers, never shared.
    #[test]
    fn a_line_that_began_before_its_period_was_applied_is_withheld() {
        let directory = tempfile::tempdir().unwrap();
        let discord = scratch_discord(&directory);
        let voice = 100000000000000807u64;
        let nell = Id::new([8; 16]).unwrap();
        let now = crate::clock::now().unwrap();
        requested(&discord, now, voice, nell, (-10, 60), Some(-10));
        discord
            .observe_sentence(
                &half(
                    voice,
                    100000000000000811,
                    minutes_from(now, -20),
                    minutes_from(now, -5),
                    "before her",
                ),
                1 << 60,
            )
            .unwrap();
        discord
            .observe_utterance(
                &spoken(
                    voice,
                    100000000000000811,
                    minutes_from(now, -20),
                    "before her, whole",
                ),
                1 << 60,
            )
            .unwrap();
        assert_eq!(
            lines_tagged(&discord, discord::kind_exclusive_message).get("before her, whole"),
            Some(&BTreeSet::new()),
            "withheld: an exclusive line naming nobody"
        );
        assert_eq!(
            lines_tagged(&discord, discord::kind_exclusive_sentence).get("before her"),
            Some(&BTreeSet::new())
        );
        assert!(lines_tagged(&discord, archive::kind_message).is_empty());
        assert!(lines_tagged(&discord, discord::kind_heard_sentence).is_empty());
    }

    /// A hands over to B while somebody speaks on: the utterance's sentence,
    /// heard while A held the channel, is A's; A's period ends and B's is
    /// applied before the final is published. The final spans both holders
    /// and nobody held the whole of it, so it is withheld (never A's, whose
    /// period it outlived, nor B's, who never held its beginning): B gets
    /// nothing of A's text, and A nothing said in B's time. What begins
    /// after B's period is applied is B's.
    #[test]
    fn an_utterance_continuing_across_a_handover_is_withheld() {
        let directory = tempfile::tempdir().unwrap();
        let discord = scratch_discord(&directory);
        let voice = 100000000000000808u64;
        let speaker = 100000000000000811;
        let (a, b) = (Id::new([7; 16]).unwrap(), Id::new([8; 16]).unwrap());
        let now = crate::clock::now().unwrap();
        let at = |m| minutes_from(now, m);
        let first = requested(&discord, now, voice, a, (-60, 60), Some(-60));
        discord
            .observe_sentence(&half(voice, speaker, at(-2), at(-1), "a's half"), 1 << 60)
            .unwrap();
        let (end, _) = discord_model::exclusive_end_fragment([first], at(0), at(0)).unwrap();
        discord.storage().publish(end, "end".to_owned()).unwrap();
        requested(&discord, now, voice, b, (0, 60), Some(0));
        discord
            .observe_utterance(&spoken(voice, speaker, at(-2), "a's half, and on"), 1 << 60)
            .unwrap();
        let later = crate::clock::now().unwrap() + hifitime::Duration::from_seconds(1.0);
        discord
            .observe_utterance(&spoken(voice, speaker, later, "b's"), 1 << 60)
            .unwrap();
        assert_eq!(
            lines_tagged(&discord, discord::kind_exclusive_sentence).get("a's half"),
            Some(&BTreeSet::from([a]))
        );
        let finals = lines_tagged(&discord, discord::kind_exclusive_message);
        assert_eq!(
            finals.get("a's half, and on"),
            Some(&BTreeSet::new()),
            "withheld: it crossed the handover"
        );
        assert_eq!(finals.get("b's"), Some(&BTreeSet::from([b])));
        assert!(lines_tagged(&discord, archive::kind_message).is_empty());
    }

    /// A's period ends while somebody speaks on: the final spans held and
    /// shared time, so it is withheld rather than shared (its sentence was
    /// A's alone) or given to A (it outlived her period).
    #[test]
    fn an_utterance_continuing_past_the_end_is_withheld_not_shared() {
        let directory = tempfile::tempdir().unwrap();
        let discord = scratch_discord(&directory);
        let voice = 100000000000000812u64;
        let speaker = 100000000000000811;
        let a = Id::new([7; 16]).unwrap();
        let now = crate::clock::now().unwrap();
        let at = |m| minutes_from(now, m);
        let period = requested(&discord, now, voice, a, (-60, 60), Some(-60));
        discord
            .observe_sentence(&half(voice, speaker, at(-2), at(-1), "held"), 1 << 60)
            .unwrap();
        let (end, _) = discord_model::exclusive_end_fragment([period], at(0), at(0)).unwrap();
        discord.storage().publish(end, "end".to_owned()).unwrap();
        discord
            .observe_utterance(
                &spoken(voice, speaker, at(-2), "held, then shared"),
                1 << 60,
            )
            .unwrap();
        assert_eq!(
            lines_tagged(&discord, discord::kind_exclusive_message).get("held, then shared"),
            Some(&BTreeSet::new())
        );
        assert!(lines_tagged(&discord, archive::kind_message).is_empty());
        assert!(lines_tagged(&discord, discord::kind_heard_sentence).is_empty());
    }

    /// Once an utterance has an exclusive observation, the publisher never
    /// publishes an ordinary copy of it: a final published after a restart,
    /// by a process that cannot read the period at all (its request is not
    /// here), keeps the audience the sentence was given. In separate commits,
    /// a reader that knows nothing of exclusive kinds finds no ordinary
    /// observation of the utterance at any point.
    #[test]
    fn an_utterance_is_never_published_shared_once_restricted() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::new(pile, Some(key));
        let voice = 100000000000000809u64;
        let kit = Id::new([7; 16]).unwrap();
        let now = crate::clock::now().unwrap();
        // As the publisher dates it: to the millisecond.
        let start = unix_millisecond(minutes_from(now, -3).to_unix_milliseconds() as u64);
        let restricted = discord_model::ExclusiveRecipients {
            periods: BTreeSet::from([Id::new([9; 16]).unwrap()]),
            recipients: BTreeSet::from([kit]),
        };
        let first = Discord::with_storage(storage.clone());
        first
            .storage()
            .publish(
                discord_model::exclusive_sentence_fragment(
                    &voice.to_string(),
                    "100000000000000811",
                    start,
                    discord_model::moment(minutes_from(now, -2)),
                    "said for kit",
                    &restricted,
                )
                .unwrap(),
                "sentence".to_owned(),
            )
            .unwrap();
        let ordinary = |discord: &Discord| {
            lines_tagged(discord, archive::kind_message).len()
                + lines_tagged(discord, discord::kind_heard_sentence).len()
        };
        assert_eq!(ordinary(&first), 0);
        // A restart: a new process over the same pile.
        let restarted = Discord::with_storage(storage.clone());
        restarted
            .observe_utterance(
                &spoken(
                    voice,
                    100000000000000811,
                    minutes_from(now, -3),
                    "said for kit, whole",
                ),
                1 << 60,
            )
            .unwrap();
        assert_eq!(ordinary(&restarted), 0, "no ordinary copy, ever");
        assert_eq!(
            lines_tagged(&restarted, discord::kind_exclusive_message).get("said for kit, whole"),
            Some(&BTreeSet::from([kit]))
        );
    }

    /// A publisher whose read of the collection is incomplete could be
    /// missing a period: it withholds the line (an exclusive line naming
    /// nobody) rather than share it, whatever it can see.
    #[test]
    fn an_incomplete_publisher_read_withholds_rather_than_shares() {
        let facts = TribleSet::new();
        assert_eq!(
            discord_model::line_audience(&facts, "100000000000000810", None, 0, 1, true),
            None,
            "a whole read with no period: shared"
        );
        assert_eq!(
            discord_model::line_audience(&facts, "100000000000000810", None, 0, 1, false),
            Some(discord_model::ExclusiveRecipients::default()),
            "an incomplete read: withheld"
        );
    }

    /// `discord exclusive request`: a persona asks for exclusive voice
    /// notifications for itself, named as Relations names it, with an end
    /// after now; `end` ends only the asker's own periods; `status` shows
    /// each period requested, active or ended; and what is said after the
    /// end is shared again.
    #[test]
    fn exclusive_voice_is_requested_by_a_persona_for_itself_and_ended_by_it() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::shared(pile.clone(), Some(key));
        let relations = crate::relations::Relations::with_storage(storage.clone());
        let person = |label: &str| {
            relations
                .add(
                    crate::relations::ProfileInput {
                        label: label.to_owned(),
                        ..Default::default()
                    },
                    None,
                    &[],
                )
                .unwrap()
                .person
        };
        let kit = person("kit");
        person("nell");
        let discord = Discord::with_storage(storage.clone());
        let channel = "100000000000000803";
        let now = crate::clock::now().unwrap();
        let in_two_hours = now + hifitime::Duration::from_seconds(7200.0);

        assert!(discord
            .request_exclusive_voice(channel, "kit", now - hifitime::Duration::from_seconds(60.0))
            .is_err());
        assert!(discord
            .request_exclusive_voice(channel, "nobody-by-this-name", in_two_hours)
            .is_err());
        let requested = discord
            .request_exclusive_voice(channel, "KIT", in_two_hours)
            .unwrap();
        assert_eq!(requested.recipients, vec![(kit, "kit".to_owned())]);
        assert_eq!(requested.end, in_two_hours);
        assert_eq!(
            requested.applied, None,
            "pending until a publisher applies it"
        );
        let (waited, _) = discord
            .wait_exclusive_applied(requested.period, Duration::from_millis(10))
            .unwrap();
        assert_eq!(waited.applied, None, "nobody applied it in time");
        discord.apply_exclusive_voice(channel, PUBLISHER).unwrap();
        let (waited, _) = discord
            .wait_exclusive_applied(requested.period, Duration::from_secs(5))
            .unwrap();
        assert!(waited.applied.is_some());

        assert!(
            discord
                .end_exclusive_voice(channel, "nell")
                .unwrap()
                .is_empty(),
            "nell has no period of her own to end"
        );
        let ended = discord.end_exclusive_voice(channel, "kit").unwrap();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].period, requested.period);
        let (status, _) = discord.exclusive_voice_periods().unwrap();
        assert!(status[0].end <= crate::clock::now().unwrap(), "ended");
        assert_eq!(status[0].ended_by, ended[0].ended_by);
        assert!(
            exclusive_status_text(&status).starts_with("ended: "),
            "{}",
            exclusive_status_text(&status)
        );
        assert!(discord
            .end_exclusive_voice(channel, "kit")
            .unwrap()
            .is_empty());

        let after = crate::clock::now().unwrap() + hifitime::Duration::from_seconds(1.0);
        discord
            .observe_utterance(
                &spoken(
                    channel.parse().unwrap(),
                    100000000000000811,
                    after,
                    "shared again",
                ),
                100000000000000000,
            )
            .unwrap();
        assert!(lines_tagged(&discord, archive::kind_message).contains_key("shared again"));
        assert!(lines_tagged(&discord, discord::kind_exclusive_message).is_empty());
    }

    /// Raw bytes remain pending; malformed selected cover is a read fault.
    #[test]
    fn discord_names_raw_pending_but_rejects_malformed_selected_attachments() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::new(pile, Some(key));
        let discord = Discord::with_storage(storage.clone());
        let channel = "100000000000000702";
        discord
            .observe(
                message_json("100000000000000720", channel, "resident", None, json!([])),
                100000000000000700,
                &mut OnePage(vec![]),
            )
            .unwrap();
        let collection = discord_collection(&storage);
        storage
            .with_pile(|pile, signer| {
                crate::storage::residual_fixture::malformed(pile, collection, signer)
            })
            .unwrap();
        assert!(!discord
            .read(ReadOptions::default())
            .unwrap()
            .notes
            .is_empty());
        storage
            .with_pile(|pile, signer| {
                crate::storage::residual_fixture::malformed_attachment(pile, collection, signer)
            })
            .unwrap();
        let error = discord.read(ReadOptions::default()).unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .is_none(),
            "a fault is not a gap: {error:#}"
        );
        assert!(discord
            .unsettled_speech(&discord_model::SayPlace::channel(channel))
            .is_err());
    }

    #[test]
    fn speaker_attribution_round_trips_through_discord_read_and_fails_closed_on_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let (pile, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::new(pile, Some(key));
        let discord = Discord::with_storage(storage);
        let channel: u64 = 100000000000000790;
        let user: u64 = 100000000000000791;
        let floor: u64 = 100000000000000700;
        let jp = Id::new([0x31; 16]).unwrap();
        let fabio = Id::new([0x32; 16]).unwrap();

        let t1 = Epoch::from_unix_seconds(1_790_500_001.0);
        let t2 = Epoch::from_unix_seconds(1_790_500_002.0);
        let mut identified = spoken(channel, user, t1, "who brought the board game?");
        identified.speaker = Some(discord_model::SpeakerAttribution::Identified {
            person: jp,
            label: "JP".to_owned(),
            score: 0.21,
            margin: Some(0.08),
        });
        discord.observe_utterance(&identified, floor).unwrap();

        let mut unknown = spoken(channel, user, t2, "hello from the hallway");
        unknown.speaker = Some(discord_model::SpeakerAttribution::Unknown {
            reason: discord_model::UnknownSpeakerReason::BelowThreshold,
            best_score: Some(0.09),
            margin: Some(0.01),
        });
        discord.observe_utterance(&unknown, floor).unwrap();

        let history = discord
            .read(ReadOptions {
                channel_id: Some(channel.to_string()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[0].speaker, identified.speaker);
        assert_eq!(history.messages[1].speaker, unknown.speaker);

        // Render must show both the identified speaker badge and explicit unknown badge.
        let mut text = String::new();
        {
            let mut emit = |part: crate::out::Part| {
                if let crate::out::Part::Text { text: chunk } = part {
                    text.push_str(&chunk);
                }
                Ok(())
            };
            let mut out = crate::out::Out::new(&mut emit);
            crate::discord::render::history(&history, &mut out).unwrap();
        }
        assert!(
            text.contains("[speaker: JP, score 0.21, margin 0.08]: who brought the board game?"),
            "{text}"
        );
        assert!(
            text.contains(
                "[speaker: unknown (below_threshold), score 0.09, margin 0.01]: hello from the hallway"
            ),
            "{text}"
        );

        // Divergent speaker observations on the same utterance anchor must not collapse.
        let mut alt = spoken(channel, user, t1, "who brought the board game?");
        alt.speaker = Some(discord_model::SpeakerAttribution::Identified {
            person: fabio,
            label: "Fabio".to_owned(),
            score: 0.19,
            margin: Some(0.05),
        });
        discord.observe_utterance(&alt, floor).unwrap();
        let divergent = discord
            .read(ReadOptions {
                channel_id: Some(channel.to_string()),
                ..Default::default()
            })
            .unwrap();
        let t1_rows: Vec<_> = divergent
            .messages
            .iter()
            .filter(|m| m.content == "who brought the board game?")
            .collect();
        assert_eq!(
            t1_rows.len(),
            2,
            "divergent speaker attributions stay visible"
        );
        assert_eq!(t1_rows[0].variant_count, 2);

        // Open-world fail-closed: an observation asserting conflicting speaker_person
        // or mixing speaker_person with kind_speaker_unknown must read as Unknown(Conflicting).
        let conflict_obs = Id::new([0x99; 16]).unwrap();
        let mut conflict_frag = entity! { ExclusiveId::force_ref(&conflict_obs) @
            discord::speaker_person: &jp,
            discord::speaker_person: &fabio,
            discord::speaker_score: 0.25_f64,
        };
        let label_h = conflict_frag.put::<blobencodings::UTF8String, _>("JP".to_owned());
        conflict_frag += entity! { ExclusiveId::force_ref(&conflict_obs) @
            discord::speaker_label: label_h,
        };
        let blobs = conflict_frag.blobs_mut().snapshot().unwrap();
        assert!(matches!(
            discord_model::read_speaker_attribution(conflict_frag.facts(), &blobs, conflict_obs),
            Some(discord_model::SpeakerAttribution::Unknown {
                reason: discord_model::UnknownSpeakerReason::Conflicting,
                ..
            })
        ));
    }

    #[test]
    fn strict_session_takes_up_uncovered_commit_when_archive_bm25_is_attached() {
        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("discord-shared.pile");
        let key_path = dir.path().join("discord.key");
        std::fs::File::create(&pile_path).unwrap();
        triblespace::core::signing_key_file::init_typed(
            &key_path,
            triblespace::core::signing::SCHEME_ML_DSA_44,
        )
        .unwrap();
        let storage = crate::storage::Storage::shared_local(pile_path, Some(key_path));
        let discord = DiscordStorage { storage: &storage };
        let marker = genid();

        let root = storage
            .with_authored(|writer, runtime| {
                let root = discord.open_collection(writer, runtime)?;
                // Attach deferred Archive BM25 mapping onto the exact same root
                // (unified D_private shape).
                let _ = writer
                    .store()
                    .attach(root, crate::archive_bm25::ArchiveTextBm25Mapping)?;
                writer.commit(root, entity! { &marker @ metadata::name: "fresh commit" })?;
                writer.store().flush()?;
                Ok(root)
            })
            .unwrap();

        let found = discord
            .with_session(|session| {
                assert!(session.unread.is_empty());
                Ok(exists!(pattern!(&session.facts, [{ marker.id @ metadata::name: _?name }])))
            })
            .expect("strict session must prepare Succinct+Rank9 without failing on deferred Archive BM25");
        assert!(found);

        // Verify the index publication persisted on disk.
        let persisted = storage
            .with_authored(|writer, _| {
                let facts = crate::storage::stored_canonical_facts_complete(
                    &writer.store().snapshot()?,
                    root,
                )?;
                let has_marker =
                    exists!(pattern!(&facts, [{ marker.id @ metadata::name: _?name }]));
                Ok(has_marker)
            })
            .unwrap();
        assert!(persisted);
        storage.close().unwrap();
    }

    #[test]
    fn strict_session_acquires_remote_unresident_foundation_and_fails_closed_when_absent() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
        use triblespace::core::blob::encodings::UnknownBlob;
        use triblespace::core::blob::Blob;
        use triblespace::core::collection::{empty_metadata_handle, KeyedCommit};
        use triblespace::core::repo::memoryrepo::MemoryRepo;
        use triblespace::core::repo::{BlobStorePut, KeyedCommitStore, StorageClose};
        use triblespace::core::signing::{SigningPublicKey, SigningSignature};
        use triblespace_net::owner::{OwnerAcquisition, OwnerAnswer};

        type Answer = Pin<Box<dyn Future<Output = OwnerAnswer> + Send>>;

        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("discord-remote.pile");
        let key_path = dir.path().join("discord.key");
        let socket = dir.path().join("run").join("acquire.sock");
        std::fs::File::create(&pile_path).unwrap();
        let signer = triblespace::core::signing_key_file::init_typed(
            &key_path,
            triblespace::core::signing::SCHEME_ML_DSA_44,
        )
        .unwrap();
        let keyed_handle = signer.public_key().get_handle();
        let host =
            crate::storage::NodeKey::Keyed(crate::storage::KeyedNode::new(signer, None).unwrap())
                .id()
                .host();
        let opened =
            triblespace::core::repo::pile::Pile::open_as_keyed(&pile_path, keyed_handle).unwrap();
        let shared_pile = crate::storage::SharedPile::new(opened);
        let storage = crate::storage::Storage::shared_from_pile(
            pile_path.clone(),
            Some(key_path.clone()),
            shared_pile.clone(),
            host,
        )
        .with_owner_socket(socket.clone());
        let discord = DiscordStorage { storage: &storage };

        let marker_readable = genid();
        let readable_frag = entity! { &marker_readable @ metadata::name: "remote say commit" };
        let readable_blob: Blob<SimpleArchive> = readable_frag.facts().to_blob();
        let readable_bytes = readable_blob.bytes.clone();
        let mut remote_mem = MemoryRepo::default();
        let readable_handle = remote_mem.put::<SimpleArchive, _>(readable_blob).unwrap();

        let root = storage
            .with_authored(|writer, runtime| {
                let root = discord.open_collection(writer, runtime)?;
                let crate::storage::NodeKey::Keyed(node) = writer.key() else {
                    anyhow::bail!("expected keyed node");
                };
                let (record, pub_blob, sig_blob) = KeyedCommit::sign(
                    node.signer(),
                    root.handle(),
                    Inline::new(readable_handle.raw),
                    empty_metadata_handle(),
                )?;
                writer.store().put::<SigningPublicKey, _>(pub_blob)?;
                writer.store().put::<SigningSignature, _>(sig_blob)?;
                writer.store().insert_keyed_commit(&record)?;
                writer.store().flush()?;
                Ok(root)
            })
            .unwrap();

        let requests = Arc::new(AtomicUsize::new(0));
        let owner_pile = shared_pile.clone();
        let owner_requests = Arc::clone(&requests);
        let expected_hash = readable_handle.raw;
        let owner_bytes = readable_bytes.clone();
        let owner =
            OwnerAcquisition::serve_at(&pile_path, &socket, move |hash: [u8; 32]| -> Answer {
                owner_requests.fetch_add(1, Ordering::SeqCst);
                let answer = if hash == expected_hash {
                    let mut pile = owner_pile.clone();
                    pile.put::<UnknownBlob, _>(Blob::<UnknownBlob>::new(owner_bytes.clone()))
                        .unwrap();
                    OwnerAnswer::Readable
                } else {
                    OwnerAnswer::NoProvider {
                        contacted: vec![[0x77; 32]],
                    }
                };
                Box::pin(async move { answer })
            })
            .unwrap();

        // Read-only strict session (take_up = false) must fail closed without acquiring.
        let stored_err = discord
            .with_session_stored(|_| Ok(()))
            .expect_err("stored strict session must fail closed on unresident remote foundation");
        assert!(
            stored_err
                .chain()
                .any(|c| c.is::<crate::storage::IncompleteAttachedRead>()),
            "{stored_err:#}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        // Owning strict session (take_up = true) acquires the missing remote blob and indexes it.
        let found = discord
            .with_session(|session| {
                assert!(session.unread.is_empty());
                Ok(exists!(
                    pattern!(&session.facts, [{ marker_readable.id @ metadata::name: _?name }])
                ))
            })
            .expect("strict session must acquire and index remote foundation via owner socket");
        assert!(found);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Now insert a second remote commit whose payload has no provider: must still fail closed.
        let marker_absent = genid();
        let absent_frag = entity! { &marker_absent @ metadata::name: "unreachably absent" };
        let absent_blob: Blob<SimpleArchive> = absent_frag.facts().to_blob();
        let absent_handle = remote_mem.put::<SimpleArchive, _>(absent_blob).unwrap();
        storage
            .with_authored(|writer, _| {
                let crate::storage::NodeKey::Keyed(node) = writer.key() else {
                    anyhow::bail!("expected keyed node");
                };
                let (record, pub_blob, sig_blob) = KeyedCommit::sign(
                    node.signer(),
                    root.handle(),
                    Inline::new(absent_handle.raw),
                    empty_metadata_handle(),
                )?;
                writer.store().put::<SigningPublicKey, _>(pub_blob)?;
                writer.store().put::<SigningSignature, _>(sig_blob)?;
                writer.store().insert_keyed_commit(&record)?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();

        let absent_err = discord
            .with_session(|_| Ok(()))
            .expect_err("missing remote foundation with no provider must still fail closed");
        assert!(
            absent_err
                .chain()
                .any(|c| c.is::<crate::storage::IncompleteAttachedRead>()),
            "{absent_err:#}"
        );
        assert!(
            absent_err
                .to_string()
                .contains(&hex::encode(absent_handle.raw))
                || format!("{absent_err:#}").contains(&hex::encode(absent_handle.raw)),
            "{absent_err:#}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        drop(owner);
        storage.close().unwrap();
        shared_pile.close().unwrap();
    }

    #[test]
    fn discord_read_and_search_report_truncation_scope() {
        let directory = tempfile::tempdir().unwrap();
        let (pile_path, key) = fresh_storage(&directory);
        let storage = crate::storage::Storage::new(pile_path.clone(), Some(key.clone()));
        let discord = Discord::with_storage(storage.clone());

        let mut seed = Fragment::empty();
        let ch_frag = discord_model::channel_fragment("5001").unwrap();
        let ch = ch_frag.root().unwrap();
        seed += ch_frag;
        let u_frag = discord_model::user_fragment("7001").unwrap();
        let u = u_frag.root().unwrap();
        let u_name = seed.put("Alice".to_owned());
        seed += u_frag;
        seed += entity! { _ @
            metadata::tag: discord::kind_user_profile,
            discord::user: u,
            archive::author_name: u_name,
        };

        let t1 = parse_iso8601("2026-12-31T10:00:00Z").unwrap();
        let t2 = parse_iso8601("2026-12-31T10:01:00Z").unwrap();
        let t3 = parse_iso8601("2026-12-31T10:02:00Z").unwrap();
        let t3_edit = parse_iso8601("2026-12-31T10:03:00Z").unwrap();

        let m1_frag = discord_model::message_anchor_fragment("9101").unwrap();
        let m1 = m1_frag.root().unwrap();
        seed += m1_frag;
        let c1 = seed.put("abcd alpha older".to_owned());
        seed += entity! { _ @
            metadata::tag: archive::kind_message,
            discord::message: m1,
            discord::channel: ch,
            archive::author: u,
            archive::content: c1,
            metadata::created_at: t1,
        };

        // Real trigram false candidate for literal query "abcd": contains both "abc" and "bcd".
        let m2_frag = discord_model::message_anchor_fragment("9102").unwrap();
        let m2 = m2_frag.root().unwrap();
        seed += m2_frag;
        let c2 = seed.put("abc bcd".to_owned());
        seed += entity! { _ @
            metadata::tag: archive::kind_message,
            discord::message: m2,
            discord::channel: ch,
            archive::author: u,
            archive::content: c2,
            metadata::created_at: t2,
        };

        // Newest message replying to m1 with two divergent latest versions.
        let m3_frag = discord_model::message_anchor_fragment("9103").unwrap();
        let m3 = m3_frag.root().unwrap();
        seed += m3_frag;
        for body in ["abcd newest one", "abcd newest two"] {
            let c3 = seed.put(body.to_owned());
            seed += entity! { _ @
                metadata::tag: archive::kind_message,
                discord::message: m3,
                discord::channel: ch,
                archive::author: u,
                archive::content: c3,
                metadata::created_at: t3,
                archive::edited_at: t3_edit,
                archive::reply_to: m1,
            };
        }

        discord
            .storage()
            .with_session(|session| session.commit(seed, "seed discord scope test".to_owned()))
            .unwrap();
        super::super::index::index(&storage).unwrap();

        // discord_read: limit counts selected message versions (4 total); parent reply snippet
        // from m1 is resolved for selected m3 without inflating total.
        for descending in [false, true] {
            let capped = discord
                .read(ReadOptions {
                    channel_id: Some("5001".to_owned()),
                    since: None,
                    limit: 1,
                    descending,
                })
                .unwrap();
            assert_eq!(capped.messages.len(), 1);
            assert_eq!(capped.messages[0].replies_to.len(), 1);
            assert_eq!(capped.messages[0].replies_to[0].quotes.len(), 1);
            assert_eq!(
                capped.notes,
                vec!["showing newest 1 of 4 Discord message version(s); pass a larger limit or limit=0 for all".to_owned()]
            );
        }
        // Single external ID with two divergent versions at limit=1 after since filter -> 1 of 2 versions.
        let since_only_divergent = discord
            .read(ReadOptions {
                channel_id: Some("5001".to_owned()),
                since: Some("2026-12-31T10:02:00Z".to_owned()),
                limit: 1,
                descending: false,
            })
            .unwrap();
        assert_eq!(since_only_divergent.messages.len(), 1);
        assert_eq!(
            since_only_divergent.notes,
            vec!["showing newest 1 of 2 Discord message version(s); pass a larger limit or limit=0 for all".to_owned()]
        );
        for limit in [4, 0] {
            let full = discord
                .read(ReadOptions {
                    channel_id: Some("5001".to_owned()),
                    since: None,
                    limit,
                    descending: false,
                })
                .unwrap();
            assert_eq!(full.messages.len(), 4);
            assert!(full.notes.is_empty(), "limit={limit}: {:?}", full.notes);
        }

        // discord_search: BM25 and literal both count 3 true matching versions (excluding "abc bcd").
        for (literal, expected_order) in [(false, "top"), (true, "newest")] {
            let capped = discord.search(Some("5001"), "abcd", literal, 1).unwrap();
            assert_eq!(capped.value.len(), 1);
            assert_eq!(
                capped.notes,
                vec![format!(
                    "showing {expected_order} 1 of 3 matching Discord message version(s); pass a larger limit or limit=0 for all"
                )]
            );
            for limit in [3, 0] {
                let full = discord
                    .search(Some("5001"), "abcd", literal, limit)
                    .unwrap();
                assert_eq!(full.value.len(), 3);
                assert!(
                    full.notes.is_empty(),
                    "literal={literal} limit={limit}: {:?}",
                    full.notes
                );
            }
        }
    }
}
