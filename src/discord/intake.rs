//! Discord intake: the messages `discord live`'s gateway session reads, stored
//! in the discord faculty's own collection.
//!
//! Every message in the configured text channels, and in DMs to the bot when
//! asked, human or bot, is written through the same ingestion the faculty's
//! pull uses, so a gateway event, its replay after a resumed session and a
//! pull that overlaps it all converge on one observation. Nothing here decides
//! what deserves attention: orient reads the collection and does that. The
//! bot's own user id, from READY, is recorded before anything is pulled, so
//! orient can tell the bot's messages from everyone else's.
//!
//! The gateway only delivers what arrives while a session is up. After every
//! READY (the first one is the backfill on start) and RESUMED, each configured
//! channel and each DM channel seen before is therefore backfilled with the
//! faculty's coverage-based pull, and so again a minute after a live write or
//! a backfill failed, backing off to fifteen minutes while that goes on.
//!
//! Intake stores a channel from the moment it was first configured, and a DM
//! channel from the earliest message heard in it as new: the state directory
//! keeps that floor for each, and nothing at or below it is stored, whether a
//! pull or the gateway brings it (an edit of an older message, the recent
//! page a backfill reconciles). A floor that is there but cannot be read
//! passes its channel over rather than reading its history. `discord read` is
//! how history comes in when it is wanted, and it stores the same
//! observations intake does, so the floor is not only kept here: the
//! collection has it too ([`crate::discord::intake_fragment`]), in the commit
//! of every message intake stores and, from a backfill that stores nothing,
//! on its own. That is what readers go by: orient's news is what was sent in
//! a channel from where its intake begins, whoever stored it, and a channel's
//! history, which would otherwise reach every window as news, never is.
//!
//! A message whose live write failed, for want of its channel's floor too, is
//! kept by id in the state directory (`intake/unstored`), and every backfill
//! fetches it again by that id until it is stored, Discord answers that it
//! does not exist or its channel is no longer intake's: the recent page a
//! backfill reconciles need not reach back to it. A backfill does that before
//! it pulls, since a DM channel's first message fetched again can begin the
//! channel or lower where it begins, and what that lets in was sent while no
//! session heard it; nothing a pull does moves a floor, so a backfill that
//! caught up has pulled everything its floors let in.
//!
//! With hearing on (the `discord-hearing` feature), what is said in the voice
//! channel comes here too, transcribed, and is stored as a message in that
//! channel ([`Work::Utterance`]): intake is the one writer of the discord
//! collection. The voice channel is heard from the
//! first time an utterance is stored in it (its floor is kept under
//! `voice/<id>`). An utterance whose write fails is kept in the state
//! directory, as `unstored-speech/<channel>-<user>-<start>.txt` (the
//! transcript) and `.wav` (the audio), and never fetched again: Discord has no
//! copy of it.
//!
//! A sentence its speaker finished while they went on talking comes here
//! before its utterance closes ([`Work::Sentence`]), and is stored as a
//! record of its own that links the utterance and is no message, so that a
//! window hears it as news before the speaker stops. One whose write fails is
//! logged and lost: the utterance, once stored, holds it with the rest.
//!
//! Who comes into and leaves the voice channel comes here too
//! ([`Work::Presence`], told apart by [`super::presence`]), and is stored as a
//! system notice in that channel, heard from the same floor as what is said
//! there. A change whose write fails is logged and lost: Discord keeps no
//! record of it to fetch again, and the next one stands on its own.
//!
//! With hearing on, the voice messages of the authors hearing was given
//! (`live --hear-voice-messages-from`; nobody's otherwise) are heard too: a
//! new message Discord flags as a voice message is stored, then its
//! recording ([`super::voice_message::recording`]) is read back out of the
//! pile, decoded, and handed to the hearing thread, which transcribes it with
//! the voice channel's transcriber and sends the transcript back here as an
//! utterance of its author in the message's channel ([`Work::Utterance`]),
//! linked to the stored recording. A recording that cannot be read, decoded
//! or handed over is logged and not heard; the message itself is stored
//! either way.
//!
//! The pile and the downloads block, so intake runs on a thread of its own,
//! and nothing that happens there reaches the rest of the process: every
//! failure is logged, a panic included, and the work goes on.

use super::gateway::{DIRECT_MESSAGES, GUILD_MESSAGES, MESSAGE_CONTENT};
use crate::discord::{Discord, PresenceChange, Sentence, Source, Utterance, DISCORD_EPOCH_MS};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// The first wait before intake pulls again after a failure.
const RETRY_FIRST: Duration = Duration::from_secs(60);
/// The longest wait between such pulls.
const RETRY_LAST: Duration = Duration::from_secs(15 * 60);
/// Pulls of one channel per backfill, each up to the faculty's page budget.
const PULLS: usize = 5;
/// Where intake keeps the messages whose live write failed, one empty file
/// each: `<channel>-<message>`, and `<channel>-<message>-new` ([`NEW_DM`])
/// for a new message in a DM channel. The name is the whole record, so no
/// marker is ever half kept: a kind written into the file after creating it
/// could be cut short by a full disk or a crash, and the empty marker left
/// would be taken for an edit's and let go once a later message began its
/// channel.
const UNSTORED: &str = "unstored";
/// What the marker of a kept new message in a DM channel ends in.
const NEW_DM: &str = "new";
/// Where each voice channel's floor is kept, beside `channels/` and `dms/`.
const VOICE: &str = "voice";
/// Where utterances whose write failed are kept, transcript and audio.
pub const UNSTORED_SPEECH: &str = "unstored-speech";

pub struct Intake {
    discord: Discord,
    source: Box<dyn Source + Send>,
    channels: Vec<NonZeroU64>,
    dms: bool,
    /// Where each channel's intake begins: `channels/<id>` for a configured
    /// channel and `dms/<id>` for a DM channel, each holding the message id
    /// nothing at or below which is stored; and `unstored/<channel>-<id>`
    /// for each message whose live write failed (`-new` after it for a new
    /// message in a DM channel).
    directory: PathBuf,
    /// The floor of a configured channel met for the first time.
    floor: u64,
    /// The bot's own user id, while it is not yet recorded.
    account: Option<String>,
    /// The bot's own user id once known: who applies exclusive voice
    /// periods ([`Discord::apply_exclusive_voice`]).
    publisher: Option<String>,
    /// The voice channel this process publishes, whose exclusive voice
    /// periods it applies; and when it last looked.
    exclusive_channel: Option<NonZeroU64>,
    exclusive_checked: Option<Instant>,
    /// Whether hearing is ready in the voice channel ([`Work::Capturing`]):
    /// no period is applied before, so `active` never stands for a channel
    /// whose voice this process cannot yet publish.
    capturing: bool,
    /// Where voice messages go to be heard, with hearing on, and whose:
    /// only these authors' voice messages are heard.
    #[cfg(feature = "discord-hearing")]
    voice_messages: Option<(
        std::sync::mpsc::Sender<super::voice_message::VoiceMessage>,
        std::collections::BTreeSet<u64>,
    )>,
}

/// One piece of work for the intake thread.
#[derive(Debug)]
pub enum Work {
    /// A MESSAGE_CREATE dispatch's message object.
    Message(Value),
    /// A MESSAGE_UPDATE dispatch's message object: an edit, possibly of a
    /// message older than where its channel's intake begins.
    Update(Value),
    /// The bot's own user id, from READY.
    Account(String),
    /// Pull every configured channel and every DM channel seen before.
    Backfill,
    /// Something said in the voice channel, transcribed.
    Utterance(Utterance),
    /// A sentence finished in the voice channel while its speaker went on:
    /// news before the utterance closes. One whose write fails is lost; the
    /// utterance keeps it.
    Sentence(Sentence),
    /// Somebody came into or left the voice channel.
    Presence(PresenceChange),
    /// Discord refused the message intents while hearing goes on: no more
    /// messages are stored, nor channels pulled (their content would be
    /// empty); utterances still are.
    NoMessages,
    /// Nothing arrived for a while: look for exclusive voice periods to
    /// apply.
    ExclusiveTick,
    /// Hearing is ready in the voice channel (its transcriber loaded):
    /// from now on exclusive voice periods there may be applied.
    Capturing,
}

/// What one piece of work came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    Stored,
    /// A message outside the configured channels, or from before where its
    /// channel's intake begins.
    Ignored,
    Recorded,
    /// Channels pulled, the failures among them (DM channels that cannot be
    /// listed count as one, and so does a bot account that cannot be
    /// recorded), whether any has more to read than this backfill took, and
    /// how many messages whose live write failed are still not stored.
    Backfilled {
        channels: usize,
        failed: usize,
        more: bool,
        unstored: usize,
    },
}

/// How often an idle intake looks for exclusive voice periods to apply.
pub const EXCLUSIVE_POLL: Duration = Duration::from_secs(1);

/// The floor from which every message sent at `time` or later is read: the
/// first Discord message id of that millisecond, less one.
pub fn floor_at(time: SystemTime) -> u64 {
    let milliseconds = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    let since_epoch =
        u64::try_from(milliseconds.saturating_sub(u128::from(DISCORD_EPOCH_MS))).unwrap_or(0);
    (since_epoch << 22).saturating_sub(1)
}

impl Intake {
    /// `floor` is where a configured channel met for the first time begins:
    /// [`floor_at`] the moment `discord live` starts.
    pub fn new(
        discord: Discord,
        source: Box<dyn Source + Send>,
        channels: Vec<NonZeroU64>,
        dms: bool,
        directory: PathBuf,
        floor: u64,
    ) -> Self {
        Self {
            discord,
            source,
            channels,
            dms,
            directory,
            floor,
            account: None,
            publisher: None,
            exclusive_channel: None,
            exclusive_checked: None,
            capturing: false,
            #[cfg(feature = "discord-hearing")]
            voice_messages: None,
        }
    }

    /// Apply the exclusive voice periods of `channel`, the voice channel this
    /// process publishes: before each piece of work and at least every
    /// [`EXCLUSIVE_POLL`] when idle, it applies the next period requested
    /// there ([`Discord::apply_exclusive_voice`]), the first time it reads
    /// it once hearing is ready ([`Work::Capturing`]), so a requester sees it
    /// active before speaking and never while nothing here can publish it.
    pub fn apply_exclusive_voice_in(&mut self, channel: NonZeroU64) {
        self.exclusive_channel = Some(channel);
    }

    /// How long the worker may wait for work before looking for exclusive
    /// voice periods to apply: None when it applies none.
    fn exclusive_tick(&self) -> Option<Duration> {
        self.exclusive_channel.map(|_| EXCLUSIVE_POLL)
    }

    /// Apply the next exclusive voice period of the channel, if it is due
    /// (`always` for a line about to be published, which must see every
    /// period applied first), hearing is ready and the bot's user id is
    /// known. A failure is logged: the line is then classified by what was
    /// applied before.
    fn apply_exclusive(&mut self, always: bool) {
        let (Some(channel), Some(publisher)) = (self.exclusive_channel, self.publisher.clone())
        else {
            return;
        };
        if !self.capturing {
            return;
        }
        let now = Instant::now();
        if !always
            && self
                .exclusive_checked
                .is_some_and(|checked| now.duration_since(checked) < EXCLUSIVE_POLL)
        {
            return;
        }
        self.exclusive_checked = Some(now);
        match self
            .discord
            .apply_exclusive_voice(&channel.to_string(), &publisher)
        {
            Ok(Some(period)) => eprintln!(
                "[discord] applied exclusive voice period {period:X} in voice channel {channel}"
            ),
            Ok(None) => {}
            Err(error) => eprintln!(
                "[discord] could not apply exclusive voice periods in voice channel {channel}: \
                 {error:#}"
            ),
        }
    }

    /// Hand the recordings of new voice messages by the users in `from` to
    /// `hearing`, decoded, once each message is stored. Nobody else's voice
    /// message is read back or decoded, and with `from` empty nobody's is.
    #[cfg(feature = "discord-hearing")]
    pub fn hear_voice_messages(
        &mut self,
        hearing: std::sync::mpsc::Sender<super::voice_message::VoiceMessage>,
        from: std::collections::BTreeSet<u64>,
    ) {
        self.voice_messages = Some((hearing, from));
    }

    /// The gateway intents intake needs.
    pub fn intents(&self) -> u64 {
        let mut intents = 0;
        if !self.channels.is_empty() {
            intents |= GUILD_MESSAGES | MESSAGE_CONTENT;
        }
        if self.dms {
            intents |= DIRECT_MESSAGES;
        }
        intents
    }

    /// Prove that the discord collection opens and takes this signer's writes.
    pub fn preflight(&self) -> Result<()> {
        self.discord.preflight_write()
    }

    pub fn handle(&mut self, work: Work) -> Result<Done> {
        let line = matches!(
            work,
            Work::Utterance(_) | Work::Sentence(_) | Work::Presence(_)
        );
        self.apply_exclusive(line);
        match work {
            Work::ExclusiveTick => Ok(Done::Recorded),
            Work::Capturing => {
                self.capturing = true;
                self.apply_exclusive(true);
                Ok(Done::Recorded)
            }
            Work::Message(message) => self.message(message, true),
            Work::Update(message) => self.message(message, false),
            Work::Account(user) => {
                crate::discord::validate_snowflake(&user).context("the bot's user id")?;
                self.publisher = Some(user.clone());
                self.account = Some(user);
                self.record_account()?;
                Ok(Done::Recorded)
            }
            Work::Backfill => Ok(self.backfill()),
            Work::Utterance(utterance) => self.utterance(utterance),
            Work::Sentence(sentence) => {
                let floor = self.keep_floor(VOICE, sentence.channel, self.floor)?;
                self.discord.observe_sentence(&sentence, floor)?;
                Ok(Done::Stored)
            }
            Work::Presence(change) => {
                let floor = self.keep_floor(VOICE, change.channel, self.floor)?;
                self.discord.observe_presence(&change, floor)?;
                Ok(Done::Stored)
            }
            Work::NoMessages => {
                self.channels.clear();
                self.dms = false;
                Ok(Done::Recorded)
            }
        }
    }

    /// Store an utterance as a message in its voice channel, which is heard
    /// from the first time one is stored in it. One whose write fails is
    /// kept in the state directory: nothing can fetch it again.
    fn utterance(&mut self, utterance: Utterance) -> Result<Done> {
        let stored = self
            .keep_floor(VOICE, utterance.channel, self.floor)
            .and_then(|floor| self.discord.observe_utterance(&utterance, floor));
        match stored {
            Ok(_) => Ok(Done::Stored),
            Err(error) => {
                keep_utterance(&self.directory.join(UNSTORED_SPEECH), &utterance);
                Err(error)
            }
        }
    }

    fn record_account(&mut self) -> Result<()> {
        if let Some(user) = &self.account {
            self.discord.record_bot_account(user)?;
            self.account = None;
        }
        Ok(())
    }

    /// Store a message the gateway delivered: `created` for a new one, else
    /// an edit.
    fn message(&mut self, message: Value, created: bool) -> Result<Done> {
        let channel = snowflake(&message["channel_id"]).context("the message names its channel")?;
        let id = snowflake(&message["id"]).context("the message has an id")?;
        // A message without a guild is a DM to the bot. The first message
        // heard in a DM channel is where its intake begins; an edit of an
        // older one is not.
        let dm = message["guild_id"].is_null();
        let new_dm = dm && created;
        let first = created.then(|| id.saturating_sub(1));
        let floor = match self.floor_for(channel, dm, first) {
            Ok(Some(floor)) => floor,
            Ok(None) => return Ok(Done::Ignored),
            // The channel is intake's (nothing else reads a floor), but where
            // it begins cannot be read or kept: the message is kept by id and
            // fetched again once it can, where the floor is checked again.
            Err(error) => {
                self.keep(channel, id, new_dm);
                return Err(error);
            }
        };
        // A new voice message of an author hearing was given: nobody else's
        // is read back or decoded.
        #[cfg(feature = "discord-hearing")]
        let recording = match (&self.voice_messages, created) {
            (Some((_, from)), true) => snowflake(&message["author"]["id"])
                .filter(|author| from.contains(author))
                .and_then(|author| {
                    super::voice_message::recording(&message).map(|recording| (author, recording))
                }),
            _ => None,
        };
        let done = self.store(message, channel, id, floor, new_dm)?;
        #[cfg(feature = "discord-hearing")]
        if let (true, Some((author, recording))) = (done == Done::Stored, recording) {
            self.hear_recording(channel, id, author, recording);
        }
        Ok(done)
    }

    /// Read a stored message's recording back out of the pile, decode it and
    /// hand it to the hearing thread. Nothing here fails the message: what
    /// goes wrong is logged, and the recording is not heard.
    #[cfg(feature = "discord-hearing")]
    fn hear_recording(
        &self,
        channel: u64,
        id: u64,
        user: u64,
        recording: super::voice_message::Recording,
    ) {
        use super::voice_message::{decode_ogg_opus, sent_ms, VoiceMessage};
        let Some((hearing, _)) = &self.voice_messages else {
            return;
        };
        let heard = (|| -> Result<VoiceMessage> {
            let (attachment, bytes) = self
                .discord
                .attachment_bytes(&recording.source_id, &recording.filename)?
                .context("the pile holds no bytes for it")?;
            let samples = decode_ogg_opus(&bytes)?;
            Ok(VoiceMessage {
                channel,
                user,
                start_ms: sent_ms(id),
                attachment,
                samples,
            })
        })();
        match heard {
            Ok(message) => {
                let seconds = message.samples.len() as f64 / super::voice_message::RATE as f64;
                match hearing.send(message) {
                    Ok(()) => eprintln!(
                        "[discord] voice message {id} in channel {channel} ({seconds:.1} s) \
                         goes to be heard"
                    ),
                    Err(_) => eprintln!(
                        "[discord] voice message {id} in channel {channel} is not heard: \
                         hearing is off"
                    ),
                }
            }
            Err(error) => eprintln!(
                "[discord] voice message {id} in channel {channel} (attachment {}) is not \
                 heard: {error:#}",
                recording.source_id
            ),
        }
    }

    /// Store one message of `channel` unless it is at or below the channel's
    /// floor. A failed write is kept by id, to be fetched again; a stored
    /// message is no longer kept.
    fn store(
        &mut self,
        message: Value,
        channel: u64,
        id: u64,
        floor: u64,
        new_dm: bool,
    ) -> Result<Done> {
        if id <= floor {
            return Ok(Done::Ignored);
        }
        match self.discord.observe(message, floor, &mut *self.source) {
            Ok(_) => {
                self.unkeep(channel, id);
                Ok(Done::Stored)
            }
            Err(error) => {
                self.keep(channel, id, new_dm);
                Err(error)
            }
        }
    }

    /// Where a message whose live write failed is kept, and whether it was
    /// kept as a new message in a DM channel.
    fn marker(&self, channel: u64, id: u64, new_dm: bool) -> PathBuf {
        let name = if new_dm {
            format!("{channel}-{id}-{NEW_DM}")
        } else {
            format!("{channel}-{id}")
        };
        self.directory.join(UNSTORED).join(name)
    }

    /// Keep a message whose live write failed, to be fetched again by its
    /// id. A new message in a DM channel says so (`new_dm`): the first one
    /// of a DM channel whose floor could not be kept then still begins it
    /// when it is fetched again, and an edit heard later does not take that
    /// away. Only a DM's can: a channel intake no longer has configured is
    /// taken for a DM channel when its message is fetched again, and must
    /// not begin as one.
    ///
    /// The kind is in the marker's name, and creating the empty file is all
    /// keeping writes: a marker is there whole or not at all. A message kept
    /// both ways is fetched again as new.
    fn keep(&self, channel: u64, id: u64, new_dm: bool) {
        let marker = self.marker(channel, id, new_dm);
        let kept = std::fs::create_dir_all(self.directory.join(UNSTORED)).and_then(|()| {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&marker)
            {
                Ok(_) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                Err(error) => Err(error),
            }
        });
        if let Err(keeping) = kept {
            eprintln!(
                "[discord] message {id} in channel {channel} is not kept to be fetched again \
                 ({}: {keeping}); only a backfill's pages may bring it",
                marker.display()
            );
        }
    }

    /// Keep a message no longer, either way it was kept: it is stored, or let
    /// go.
    fn unkeep(&self, channel: u64, id: u64) {
        for new_dm in [false, true] {
            let marker = self.marker(channel, id, new_dm);
            match std::fs::remove_file(&marker) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => eprintln!(
                    "[discord] message {id} is no longer to be fetched again, but {} stays: \
                     {error}",
                    marker.display()
                ),
            }
        }
    }

    /// Where intake stores `channel` from, or None where it does not store
    /// it: a configured channel's floor, kept the first time it is met; a DM
    /// channel's (with DMs asked for), one below the earliest message heard
    /// in it as new.
    ///
    /// `first` is one below a message heard as new: a MESSAGE_CREATE, live
    /// or kept by id and fetched again. In a DM channel it is kept as the
    /// floor when there is none, and lowers a floor above it, which a later
    /// message set because it was handled first (the gateway's order, or a
    /// later kept message fetched again before an earlier one, or stored live
    /// before the earlier one is fetched again). Everything that lowering
    /// lets in was sent after a message heard as new, so none of it is the
    /// channel's history, and every message heard as new is stored whatever
    /// the order. Nothing else moves a floor: not an edit, not a pull, and
    /// never a configured channel's.
    fn floor_for(&self, channel: u64, dm: bool, first: Option<u64>) -> Result<Option<u64>> {
        if self.channels.iter().any(|id| id.get() == channel) {
            return self.keep_floor("channels", channel, self.floor).map(Some);
        }
        if !(self.dms && dm) {
            return Ok(None);
        }
        match (self.floor("dms", channel)?, first) {
            (Some(floor), Some(first)) if first < floor => {
                eprintln!(
                    "[discord] DM channel {channel} begins earlier, at message {}, heard as new \
                     after a later one",
                    first + 1
                );
                self.write_floor("dms", channel, first).map(Some)
            }
            (Some(floor), _) => Ok(Some(floor)),
            (None, Some(first)) => self.write_floor("dms", channel, first).map(Some),
            (None, None) => Ok(None),
        }
    }

    /// The floor kept for `channel` under `kind`, None while there is none.
    /// A floor that is there but cannot be read is an error, never "none":
    /// the channel is then passed over, not read from its history.
    fn floor(&self, kind: &str, channel: u64) -> Result<Option<u64>> {
        let path = self.directory.join(kind).join(channel.to_string());
        match std::fs::read_to_string(&path) {
            Ok(floor) => floor
                .trim()
                .parse()
                .map(Some)
                .with_context(|| format!("{} holds no message id", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    /// The floor kept for `channel` under `kind`, keeping `first` as it when
    /// there is none yet.
    fn keep_floor(&self, kind: &str, channel: u64, first: u64) -> Result<u64> {
        if let Some(floor) = self.floor(kind, channel)? {
            return Ok(floor);
        }
        self.write_floor(kind, channel, first)
    }

    /// Keep `floor` as where `channel` begins under `kind`.
    fn write_floor(&self, kind: &str, channel: u64, floor: u64) -> Result<u64> {
        let directory = self.directory.join(kind);
        let path = directory.join(channel.to_string());
        std::fs::create_dir_all(&directory)
            .with_context(|| format!("create {}", directory.display()))?;
        // Written aside and renamed in, so a floor is never half there.
        let staging = directory.join(format!(".{channel}"));
        std::fs::write(&staging, floor.to_string())
            .with_context(|| format!("write {}", staging.display()))?;
        std::fs::rename(&staging, &path)
            .with_context(|| format!("keep the floor in {}", path.display()))?;
        Ok(floor)
    }

    /// Every channel to backfill, with where its intake begins: the
    /// configured ones, then the DM channels seen before; and whether the
    /// DM channels seen before could not be listed, which the backfill
    /// counts as one channel that failed.
    fn backfill_channels(&self) -> (Vec<(u64, Result<u64>)>, bool) {
        let mut channels: Vec<(u64, Result<u64>)> = self
            .channels
            .iter()
            .map(|id| (id.get(), self.keep_floor("channels", id.get(), self.floor)))
            .collect();
        let mut unlisted = false;
        if self.dms {
            let directory = self.directory.join("dms");
            let entries = match std::fs::read_dir(&directory) {
                Ok(entries) => entries.flatten().collect(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => {
                    eprintln!(
                        "[discord] the DM channels seen before are unknown ({}: {error}); \
                         none is backfilled",
                        directory.display()
                    );
                    unlisted = true;
                    Vec::new()
                }
            };
            for entry in entries {
                let Some(id) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                    continue;
                };
                if channels.iter().any(|(channel, _)| *channel == id) {
                    continue;
                }
                match self.floor("dms", id) {
                    Ok(Some(floor)) => channels.push((id, Ok(floor))),
                    Ok(None) => {}
                    Err(error) => channels.push((id, Err(error))),
                }
            }
        }
        (channels, unlisted)
    }

    /// Every message whose live write failed, once each by (channel, id), in
    /// id order within each channel, and new when either of its markers
    /// says so.
    fn kept(&self) -> Result<BTreeMap<(u64, u64), bool>> {
        let directory = self.directory.join(UNSTORED);
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(BTreeMap::new())
            }
            Err(error) => return Err(error).with_context(|| directory.display().to_string()),
        };
        let mut kept: BTreeMap<(u64, u64), bool> = BTreeMap::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let (name, new_dm) = match name
                .strip_suffix(NEW_DM)
                .and_then(|name| name.strip_suffix('-'))
            {
                Some(name) => (name, true),
                None => (name, false),
            };
            let Some((channel, id)) = name.split_once('-') else {
                continue;
            };
            let (Ok(channel), Ok(id)) = (channel.parse(), id.parse()) else {
                continue;
            };
            *kept.entry((channel, id)).or_default() |= new_dm;
        }
        Ok(kept)
    }

    /// Fetch every message whose live write failed again, by its id, and
    /// store it, oldest first in each channel; one Discord answers does not
    /// exist, or that is not intake's to store, is let go. How many are
    /// still not stored.
    fn retry_unstored(&mut self) -> usize {
        let kept = match self.kept() {
            Ok(kept) => kept,
            Err(error) => {
                eprintln!("[discord] the messages to fetch again are unknown ({error:#})");
                return 1;
            }
        };
        let mut unstored = 0;
        for ((channel, id), new_dm) in kept {
            match self.refetch(channel, id, new_dm) {
                Ok(Done::Stored) => {
                    eprintln!("[discord] stored Discord message {id}, fetched again");
                }
                Ok(_) => {
                    eprintln!(
                        "[discord] Discord message {id} in channel {channel} does not exist or \
                         is not intake's to store; not fetched again"
                    );
                    self.unkeep(channel, id);
                }
                Err(error) => {
                    unstored += 1;
                    eprintln!(
                        "[discord] fetching Discord message {id} in channel {channel} again \
                         failed: {error:#}"
                    );
                }
            }
        }
        unstored
    }

    /// One message fetched again by its id and stored as the gateway's
    /// would be: Ignored when it is not intake's to store or Discord answers
    /// that it does not exist.
    fn refetch(&mut self, channel: u64, id: u64, new_dm: bool) -> Result<Done> {
        // Whether the channel is still intake's comes first, so a message in
        // a channel intake no longer serves is let go without asking Discord,
        // which may refuse that channel. REST names no guild: a channel intake
        // does not have configured is a DM channel, stored once a message was
        // heard in it, or from this one when it was the first.
        let first = new_dm.then(|| id.saturating_sub(1));
        let Some(floor) = self.floor_for(channel, true, first)? else {
            return Ok(Done::Ignored);
        };
        if id <= floor {
            return Ok(Done::Ignored);
        }
        // Only Discord's answer that the message does not exist lets it go.
        // An empty page is no such answer: it is also what a channel whose
        // history the bot may not read gives, and the message fetched by id
        // is then refused, an error that keeps it.
        let Some(message) = self.source.message(&channel.to_string(), id)? else {
            return Ok(Done::Ignored);
        };
        anyhow::ensure!(
            snowflake(&message["id"]) == Some(id),
            "Discord answered message {id} with message {}",
            message["id"]
        );
        self.store(message, channel, id, floor, new_dm)
    }

    fn backfill(&mut self) -> Done {
        // Nothing is pulled or fetched again before the bot's own account is
        // known, or its earlier messages would be stored as somebody else's.
        // Every channel then failed, and the account counts as one more, as
        // DM channels that cannot be listed do, and every kept message is
        // still not stored: the backfill has not caught up even when there
        // is no channel to pull and nothing kept yet, so the account is
        // tried again.
        if let Err(error) = self.record_account() {
            eprintln!(
                "[discord] recording the bot account failed, so nothing is pulled: {error:#}"
            );
            let (channels, unlisted) = self.backfill_channels();
            let count = channels.len() + usize::from(unlisted) + 1;
            return Done::Backfilled {
                channels: count,
                failed: count,
                more: false,
                unstored: self.kept().map_or(1, |kept| kept.len()),
            };
        }
        // The kept messages first: one fetched again can begin a DM channel
        // or lower where it begins, and the channels are then pulled from
        // where they begin now. Nothing a pull does moves a floor.
        let unstored = self.retry_unstored();
        let (channels, unlisted) = self.backfill_channels();
        let count = channels.len() + usize::from(unlisted);
        let mut failed = usize::from(unlisted);
        let mut more = false;
        for (channel, floor) in channels {
            let floor = match floor {
                Ok(floor) => floor,
                Err(error) => {
                    failed += 1;
                    eprintln!(
                        "[discord] where Discord channel {channel} begins is unknown, so it \
                         is passed over: {error:#}"
                    );
                    continue;
                }
            };
            let mut stored = 0;
            for pull in 1..=PULLS {
                match self.discord.pull_channel(
                    &channel.to_string(),
                    Some(floor),
                    &mut *self.source,
                ) {
                    Ok(receipt) => {
                        stored += receipt.observations;
                        if !receipt.more {
                            break;
                        }
                        more |= pull == PULLS;
                    }
                    Err(error) => {
                        failed += 1;
                        eprintln!(
                            "[discord] backfilling Discord channel {channel} failed: {error:#}"
                        );
                        break;
                    }
                }
            }
            if stored > 0 {
                eprintln!("[discord] backfilled {stored} Discord messages in channel {channel}");
            }
        }
        Done::Backfilled {
            channels: count,
            failed,
            more,
            unstored,
        }
    }
}

/// When intake pulls again on its own: soon after a live write failed, and
/// again, each wait longer, while backfills fail or leave more to read; never
/// once a backfill caught up.
#[derive(Debug, Default)]
struct Retry {
    due: Option<Instant>,
    wait: Duration,
}

impl Retry {
    /// A live write failed: pull after the current wait, unless one is due.
    fn soon(&mut self, now: Instant) {
        self.due.get_or_insert(now + self.wait.max(RETRY_FIRST));
    }

    /// A backfill did not catch up: pull again after a longer wait.
    fn again(&mut self, now: Instant) {
        self.wait = (self.wait * 2).clamp(RETRY_FIRST, RETRY_LAST);
        self.due = Some(now + self.wait);
    }

    /// Everything is stored.
    fn caught_up(&mut self) {
        *self = Self::default();
    }

    /// The next piece of work: what arrives, a backfill once one is due, or
    /// with `tick` an [`Work::ExclusiveTick`] after that long with nothing.
    /// None once the inbox is closed.
    fn next(&mut self, inbox: &Receiver<Work>, tick: Option<Duration>) -> Option<Work> {
        let now = Instant::now();
        let wait = match (self.due, tick) {
            (None, None) => return inbox.recv().ok(),
            (Some(due), None) => due.saturating_duration_since(now),
            (None, Some(tick)) => tick,
            (Some(due), Some(tick)) => due.saturating_duration_since(now).min(tick),
        };
        match inbox.recv_timeout(wait) {
            Ok(work) => Some(work),
            Err(RecvTimeoutError::Timeout) => match self.due {
                Some(due) if Instant::now() >= due => {
                    self.due = None;
                    Some(Work::Backfill)
                }
                _ => Some(Work::ExclusiveTick),
            },
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }
}

/// The intake thread, fed through [`Worker::send`].
pub struct Worker {
    sender: Option<std::sync::mpsc::Sender<Work>>,
    /// Set when the process stops: queued backfills are passed over, since the
    /// next start pulls everything again anyway.
    stopping: Arc<AtomicBool>,
    /// Resolves when the thread has finished.
    finished: Option<tokio::sync::oneshot::Receiver<()>>,
    stopped: bool,
}

pub fn start(mut intake: Intake) -> Worker {
    let (sender, inbox) = std::sync::mpsc::channel::<Work>();
    let stopping = Arc::new(AtomicBool::new(false));
    let (done, finished) = tokio::sync::oneshot::channel();
    let passing = stopping.clone();
    std::thread::Builder::new()
        .name("discord-intake".to_owned())
        .spawn(move || {
            let mut retry = Retry::default();
            while let Some(work) = retry.next(&inbox, intake.exclusive_tick()) {
                if passing.load(Ordering::SeqCst) && matches!(work, Work::Backfill) {
                    continue;
                }
                let what = match &work {
                    Work::Message(message) => format!(
                        "Discord message {}",
                        message["id"].as_str().unwrap_or("without an id")
                    ),
                    Work::Update(message) => format!(
                        "the edit of Discord message {}",
                        message["id"].as_str().unwrap_or("without an id")
                    ),
                    Work::Account(user) => format!("the bot account {user}"),
                    Work::Backfill => "the backfill".to_owned(),
                    Work::NoMessages => "the end of message intake".to_owned(),
                    Work::ExclusiveTick => "the exclusive voice periods".to_owned(),
                    Work::Capturing => "hearing ready".to_owned(),
                    // Never what was said: only who, where, when and how much.
                    Work::Utterance(utterance) => format!(
                        "the utterance of user {} in voice channel {} at {} ms ({} characters, \
                         {} bytes of audio)",
                        utterance.user,
                        utterance.channel,
                        utterance.start_ms,
                        utterance.transcript.chars().count(),
                        utterance.wav.len()
                    ),
                    Work::Sentence(sentence) => format!(
                        "the sentence user {} finished in voice channel {} at {} ms ({} \
                         characters)",
                        sentence.user,
                        sentence.channel,
                        sentence.heard_ms,
                        sentence.text.chars().count()
                    ),
                    Work::Presence(change) => format!(
                        "that user {} {} voice channel {} at {} ms",
                        change.user,
                        change.presence.verb(),
                        change.channel,
                        change.seen_ms
                    ),
                };
                // An utterance is kept should storing it panic: nothing can
                // fetch it again.
                let spoken = match &work {
                    Work::Utterance(utterance) => Some(utterance.clone()),
                    _ => None,
                };
                // Nothing fetches a presence change again either; it is lost,
                // and so is a sentence, which its utterance keeps.
                let lost = matches!(work, Work::Presence(_) | Work::Sentence(_));
                let handled =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| intake.handle(work)));
                match handled {
                    Ok(Ok(Done::Stored)) => eprintln!("[discord] stored {what}"),
                    Ok(Ok(Done::Backfilled {
                        channels,
                        failed,
                        more,
                        unstored,
                    })) => {
                        if failed > 0 {
                            eprintln!("[discord] backfill: {failed} of {channels} channels failed");
                        }
                        if unstored > 0 {
                            eprintln!(
                                "[discord] backfill: {unstored} messages whose live write \
                                 failed are still not stored"
                            );
                        }
                        if failed > 0 || more || unstored > 0 {
                            retry.again(Instant::now());
                        } else {
                            retry.caught_up();
                        }
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(error)) if spoken.is_some() => {
                        eprintln!(
                            "[discord] storing {what} failed: {error:#}; it is kept in \
                             {UNSTORED_SPEECH}/"
                        );
                    }
                    Ok(Err(error)) if lost => {
                        eprintln!("[discord] storing {what} failed: {error:#}; it is lost");
                    }
                    Ok(Err(error)) => {
                        eprintln!(
                            "[discord] storing {what} failed: {error:#}; a backfill fetches it \
                             again"
                        );
                        retry.soon(Instant::now());
                    }
                    Err(_) => {
                        eprintln!("[discord] storing {what} panicked; intake goes on");
                        match spoken {
                            Some(utterance) => {
                                keep_utterance(&intake.directory.join(UNSTORED_SPEECH), &utterance)
                            }
                            None if lost => {}
                            None => retry.soon(Instant::now()),
                        }
                    }
                }
            }
            let _ = done.send(());
        })
        .expect("spawn the intake thread");
    Worker {
        sender: Some(sender),
        stopping,
        finished: Some(finished),
        stopped: false,
    }
}

/// A way into the intake thread besides [`Worker::send`], for work that does
/// not come from the gateway session: what the voice connection hears.
#[derive(Clone)]
pub struct Inbox(std::sync::mpsc::Sender<Work>);

impl Inbox {
    /// Hand `work` to the intake thread; it comes back if the thread is gone.
    pub fn send(&self, work: Work) -> std::result::Result<(), Work> {
        self.0.send(work).map_err(|refused| refused.0)
    }
}

impl Worker {
    /// Another way into the intake thread, while it runs. The thread ends
    /// once every way in is dropped, so an inbox handed out delays the end of
    /// [`Self::stop`] (up to its limit) until its holder lets go.
    pub fn inbox(&self) -> Option<Inbox> {
        self.sender.clone().map(Inbox)
    }

    /// A worker whose work goes to `sender`, with no thread of its own.
    #[cfg(test)]
    pub fn from_sender(sender: std::sync::mpsc::Sender<Work>) -> Self {
        Self {
            sender: Some(sender),
            stopping: Arc::new(AtomicBool::new(false)),
            finished: None,
            stopped: false,
        }
    }

    pub fn send(&mut self, work: Work) {
        let sent = self
            .sender
            .as_ref()
            .is_some_and(|sender| sender.send(work).is_ok());
        if !sent && !self.stopped {
            eprintln!("[discord] the intake thread has stopped; Discord messages are not stored");
            self.stopped = true;
        }
    }

    /// Let queued messages be stored, for at most `limit`; queued backfills
    /// are passed over. A thread still busy after that is left behind, and
    /// ends with the process.
    pub async fn stop(mut self, limit: Duration) {
        self.stopping.store(true, Ordering::SeqCst);
        drop(self.sender.take());
        let Some(finished) = self.finished.take() else {
            return;
        };
        if tokio::time::timeout(limit, finished).await.is_err() {
            eprintln!("[discord] intake still busy after {limit:?}; leaving it");
        }
    }
}

fn snowflake(value: &Value) -> Option<u64> {
    value.as_str().and_then(|id| id.parse().ok())
}

/// Keep an utterance whose write failed in `directory`: its transcript as
/// `<channel>-<user>-<start>.txt` and its audio as the `.wav` beside it, or,
/// heard from a stored attachment, that attachment's id as the `.attachment`
/// beside it, each written aside and renamed in, so none is ever half there.
/// A failure to keep it is logged with its size, never its words.
///
/// What is kept carries no audience: nothing replays it today. Any future
/// replay must publish it with the audience its line would have had then
/// (the exclusive voice period it began in, [`crate::discord::line_audience`]),
/// never as shared by default.
pub fn keep_utterance(directory: &std::path::Path, utterance: &Utterance) {
    let name = format!(
        "{}-{}-{}",
        utterance.channel, utterance.user, utterance.start_ms
    );
    let attachment = utterance
        .attachment
        .map(|attachment| format!("{attachment:X}\n"));
    let kept = std::fs::create_dir_all(directory).and_then(|()| {
        let audio = match &attachment {
            Some(attachment) => ("attachment", attachment.as_bytes()),
            None => ("wav", utterance.wav.as_slice()),
        };
        for (extension, bytes) in [audio, ("txt", utterance.transcript.as_bytes())] {
            let staging = directory.join(format!(".{name}.{extension}"));
            std::fs::write(&staging, bytes)?;
            std::fs::rename(&staging, directory.join(format!("{name}.{extension}")))?;
        }
        Ok(())
    });
    if let Err(error) = kept {
        eprintln!(
            "[discord] the utterance {name} ({} characters, {} bytes of audio) could not be \
             kept in {}: {error}; it is lost",
            utterance.transcript.chars().count(),
            utterance.wav.len(),
            directory.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discord::{PageRequest, ReadOptions};
    use anyhow::anyhow;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};

    const CHANNEL: u64 = 100000000000000200;
    const GUILD: &str = "100000000000000300";
    const AUTHOR: &str = "100000000000000400";
    /// Where a configured channel met for the first time begins.
    const FLOOR: u64 = 100000000000000000;

    /// Discord without a network: pages of stored message objects per
    /// channel, paged as Discord pages them (`after` gives the messages
    /// right after it, every page newest first), and attachment bytes per
    /// URL. Every page request and every message fetched by id is recorded.
    /// A channel whose history the bot may not read (`unreadable`) answers
    /// as Discord does: its pages are empty, and a message fetched by id is
    /// refused.
    #[derive(Clone, Default)]
    struct Fake {
        messages: Arc<Mutex<BTreeMap<String, Vec<Value>>>>,
        attachments: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
        pages: Arc<Mutex<Vec<(String, PageRequest)>>>,
        fetched: Arc<Mutex<Vec<(String, u64)>>>,
        unreadable: Arc<Mutex<BTreeSet<String>>>,
    }

    impl Source for Fake {
        fn page(&mut self, channel_id: &str, request: PageRequest) -> Result<Vec<Value>> {
            self.pages
                .lock()
                .unwrap()
                .push((channel_id.to_owned(), request));
            if self.unreadable.lock().unwrap().contains(channel_id) {
                return Ok(Vec::new());
            }
            let mut page: Vec<Value> = self
                .messages
                .lock()
                .unwrap()
                .get(channel_id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|message| {
                    let id = id_of(message);
                    request.after.is_none_or(|after| id > after)
                        && request.before.is_none_or(|before| id < before)
                })
                .collect();
            page.sort_by_key(id_of);
            let limit = request.limit as usize;
            let mut page = if request.after.is_some() {
                page.into_iter().take(limit).collect()
            } else {
                page.split_off(page.len().saturating_sub(limit))
            };
            page.reverse();
            Ok(page)
        }

        fn message(&mut self, channel_id: &str, message_id: u64) -> Result<Option<Value>> {
            self.fetched
                .lock()
                .unwrap()
                .push((channel_id.to_owned(), message_id));
            anyhow::ensure!(
                !self.unreadable.lock().unwrap().contains(channel_id),
                "discord read of message {message_id} failed (403 Forbidden): \
                 {{\"message\": \"Missing Permissions\", \"code\": 50013}}"
            );
            Ok(self
                .messages
                .lock()
                .unwrap()
                .get(channel_id)
                .and_then(|messages| {
                    messages
                        .iter()
                        .find(|message| id_of(message) == message_id)
                        .cloned()
                }))
        }

        fn attachment(&mut self, url: &str, _limit: u64) -> Result<Vec<u8>> {
            self.attachments
                .lock()
                .unwrap()
                .get(url)
                .cloned()
                .ok_or_else(|| anyhow!("no such attachment {url}"))
        }
    }

    fn id_of(message: &Value) -> u64 {
        message["id"].as_str().unwrap().parse().unwrap()
    }

    /// A message object as REST returns it.
    fn rest(id: &str, channel: u64, content: &str, attachment_url: Option<&str>) -> Value {
        let attachments = match attachment_url {
            Some(url) => json!([{
                "id": format!("{id}9"), "url": url, "filename": "photo.png",
                "content_type": "image/png", "size": 5
            }]),
            None => json!([]),
        };
        json!({
            "id": id,
            "channel_id": channel.to_string(),
            "type": 0,
            "content": content,
            "author": {"id": AUTHOR, "username": "ada", "global_name": "Ada"},
            // One second per message id, so the stored order is the id order.
            "timestamp": format!("2026-09-26T08:00:{:02}Z", id.parse::<u64>().unwrap() % 60),
            "edited_timestamp": null,
            "attachments": attachments,
            "referenced_message": null,
        })
    }

    /// The same message as a gateway MESSAGE_CREATE carries it: the guild,
    /// the author's member record and mentions besides, and the attachment
    /// behind a differently signed URL.
    fn gateway(message: &Value) -> Value {
        let mut message = message.clone();
        message["guild_id"] = json!(GUILD);
        message["member"] = json!({"roles": [], "joined_at": "2026-01-01T00:00:00Z"});
        message["mentions"] = json!([]);
        if let Some(attachment) = message["attachments"].get_mut(0) {
            attachment["url"] = json!("https://cdn.example/photo.png?ex=gateway");
        }
        message
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        discord: Discord,
        fake: Fake,
        state: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            crate::test_support::clear_ambient_environment();
            let directory = tempfile::tempdir().unwrap();
            let pile = directory.path().join("intake.pile");
            let key = directory.path().join("intake.key");
            std::fs::File::create(&pile).unwrap();
            crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
            let fake = Fake::default();
            for (url, bytes) in [
                ("https://cdn.example/photo.png?ex=gateway", b"image"),
                ("https://cdn.example/photo.png?ex=rest", b"image"),
            ] {
                fake.attachments
                    .lock()
                    .unwrap()
                    .insert(url.to_owned(), bytes.to_vec());
            }
            Self {
                discord: Discord::new(pile, Some(key)),
                fake,
                state: directory.path().join("intake"),
                _directory: directory,
            }
        }

        fn intake(&self, channels: &[u64], dms: bool) -> Intake {
            Intake::new(
                self.discord.clone(),
                Box::new(self.fake.clone()),
                channels
                    .iter()
                    .map(|id| NonZeroU64::new(*id).unwrap())
                    .collect(),
                dms,
                self.state.clone(),
                FLOOR,
            )
        }

        fn serve(&self, channel: u64, messages: Vec<Value>) {
            self.fake
                .messages
                .lock()
                .unwrap()
                .insert(channel.to_string(), messages);
        }

        /// Every stored message in `channel`: (content, attachments, variants).
        fn stored(&self, channel: u64) -> Vec<(String, usize, usize)> {
            self.discord
                .read(ReadOptions {
                    channel_id: Some(channel.to_string()),
                    limit: 0,
                    ..ReadOptions::default()
                })
                .unwrap()
                .messages
                .into_iter()
                .map(|message| {
                    (
                        message.content,
                        message.attachments.len(),
                        message.variant_count,
                    )
                })
                .collect()
        }
    }

    #[test]
    fn a_gateway_message_is_stored_once_under_replay_and_an_overlapping_pull() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        assert_eq!(intake.intents(), GUILD_MESSAGES | MESSAGE_CONTENT);
        let first = rest(
            "100000000000000501",
            CHANNEL,
            "look at this",
            Some("https://cdn.example/photo.png?ex=rest"),
        );
        // What the gateway adds, and the attachment's signed URL, are not
        // part of the message: both shapes are one observation.
        let bytes = |_: &str, _: u64| Ok(b"image".to_vec());
        assert_eq!(
            crate::discord::operations::observed_fragment(gateway(&first), bytes).unwrap(),
            crate::discord::operations::observed_fragment(first.clone(), bytes).unwrap()
        );
        assert_eq!(
            intake.handle(Work::Message(gateway(&first))).unwrap(),
            Done::Stored
        );
        assert_eq!(fixture.stored(CHANNEL), [("look at this".to_owned(), 1, 1)]);

        // A resumed session replays the event: nothing new.
        assert_eq!(
            intake.handle(Work::Message(gateway(&first))).unwrap(),
            Done::Stored
        );
        assert_eq!(fixture.stored(CHANNEL), [("look at this".to_owned(), 1, 1)]);

        // A backfill whose REST pages overlap the live message converges on
        // the same observation, and adds only what the gateway missed.
        let second = rest("100000000000000502", CHANNEL, "and this", None);
        fixture.serve(CHANNEL, vec![first.clone(), second]);
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        assert_eq!(
            fixture.stored(CHANNEL),
            [
                ("look at this".to_owned(), 1, 1),
                ("and this".to_owned(), 0, 1)
            ]
        );
        // The next backfill starts after the covered frontier, and the same
        // messages once more change nothing.
        intake.handle(Work::Backfill).unwrap();
        let pages = fixture.fake.pages.lock().unwrap().clone();
        assert_eq!(
            pages[0].1.after,
            Some(FLOOR),
            "the first pull reads forward from the channel's floor"
        );
        assert!(pages
            .iter()
            .any(|(_, request)| request.after == Some(100000000000000502)));
        assert_eq!(fixture.stored(CHANNEL).len(), 2);
    }

    #[test]
    fn only_configured_channels_and_asked_for_dms_are_stored() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let elsewhere = rest("100000000000000601", CHANNEL + 1, "elsewhere", None);
        assert_eq!(
            intake.handle(Work::Message(gateway(&elsewhere))).unwrap(),
            Done::Ignored
        );
        let dm = rest("100000000000000602", CHANNEL + 2, "a DM", None);
        assert_eq!(
            intake.handle(Work::Message(dm.clone())).unwrap(),
            Done::Ignored
        );
        assert!(fixture.stored(CHANNEL + 2).is_empty());

        // With DMs asked for, a DM is stored and its channel remembered, so a
        // later backfill (after a restart, say) pulls it too.
        let mut intake = fixture.intake(&[CHANNEL], true);
        assert_eq!(
            intake.intents(),
            GUILD_MESSAGES | MESSAGE_CONTENT | DIRECT_MESSAGES
        );
        assert_eq!(intake.handle(Work::Message(dm)).unwrap(), Done::Stored);
        assert_eq!(fixture.stored(CHANNEL + 2), [("a DM".to_owned(), 0, 1)]);
        let mut restarted = fixture.intake(&[CHANNEL], true);
        restarted.handle(Work::Backfill).unwrap();
        let pulled: Vec<String> = fixture
            .fake
            .pages
            .lock()
            .unwrap()
            .iter()
            .map(|(channel, _)| channel.clone())
            .collect();
        assert!(pulled.contains(&CHANNEL.to_string()));
        assert!(pulled.contains(&(CHANNEL + 2).to_string()));
        assert!(!pulled.contains(&(CHANNEL + 1).to_string()));
        // DMs alone ask for no privileged intent.
        assert_eq!(fixture.intake(&[], true).intents(), DIRECT_MESSAGES);
    }

    #[test]
    fn a_message_whose_attachment_cannot_be_fetched_waits_for_the_backfill() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let message = rest(
            "100000000000000701",
            CHANNEL,
            "with a file",
            Some("https://cdn.example/photo.png?ex=rest"),
        );
        let mut live = gateway(&message);
        live["attachments"][0]["url"] = json!("https://cdn.example/expired");
        assert!(intake.handle(Work::Message(live)).is_err());
        assert!(fixture.stored(CHANNEL).is_empty());
        fixture.serve(CHANNEL, vec![message]);
        intake.handle(Work::Backfill).unwrap();
        assert_eq!(fixture.stored(CHANNEL), [("with a file".to_owned(), 1, 1)]);
    }

    /// A channel's history from before intake met it stays out (it would all
    /// be news); what came after, the process up or not, comes in. A DM channel
    /// begins with the first message heard in it.
    #[test]
    fn a_channel_is_stored_from_its_floor_and_a_dm_channel_from_its_first_message() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], true);
        fixture.serve(
            CHANNEL,
            vec![
                rest(&(FLOOR - 2).to_string(), CHANNEL, "history", None),
                rest(&(FLOOR - 1).to_string(), CHANNEL, "more history", None),
                rest(&(FLOOR + 1).to_string(), CHANNEL, "while down", None),
            ],
        );
        let dm = CHANNEL + 2;
        let heard = rest(&(FLOOR + 10).to_string(), dm, "hello bot", None);
        fixture.serve(
            dm,
            vec![
                rest(&(FLOOR + 5).to_string(), dm, "an old DM", None),
                heard.clone(),
                rest(&(FLOOR + 11).to_string(), dm, "while down", None),
            ],
        );
        assert_eq!(intake.handle(Work::Message(heard)).unwrap(), Done::Stored);
        // A restarted process keeps the floors it began with.
        let mut restarted = fixture.intake(&[CHANNEL], true);
        restarted.handle(Work::Backfill).unwrap();
        assert_eq!(fixture.stored(CHANNEL), [("while down".to_owned(), 0, 1)]);
        assert_eq!(
            fixture.stored(dm),
            [
                ("hello bot".to_owned(), 0, 1),
                ("while down".to_owned(), 0, 1)
            ]
        );
    }

    /// Nothing at or below a channel's floor is stored, however it comes:
    /// the recent page every backfill after the first reconciles reaches
    /// back past the floor in a quiet channel, and the gateway delivers edits
    /// of older messages. A DM channel heard of first through such an edit
    /// has not begun.
    #[test]
    fn nothing_at_or_below_a_floor_is_stored_on_any_path() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], true);
        let dm = CHANNEL + 2;
        fixture.serve(
            CHANNEL,
            vec![
                rest(&(FLOOR - 2).to_string(), CHANNEL, "history", None),
                rest(&(FLOOR - 1).to_string(), CHANNEL, "more history", None),
                rest(&(FLOOR + 1).to_string(), CHANNEL, "after", None),
            ],
        );
        let heard = rest(&(FLOOR + 10).to_string(), dm, "hello bot", None);
        fixture.serve(
            dm,
            vec![
                rest(&(FLOOR + 5).to_string(), dm, "an old DM", None),
                heard.clone(),
            ],
        );
        assert_eq!(intake.handle(Work::Message(heard)).unwrap(), Done::Stored);
        for _ in 0..3 {
            intake.handle(Work::Backfill).unwrap();
        }
        let reconciled = |channel: u64| {
            fixture
                .fake
                .pages
                .lock()
                .unwrap()
                .iter()
                .any(|(id, request)| {
                    *id == channel.to_string()
                        && request.after.is_none()
                        && request.before.is_none()
                })
        };
        assert!(reconciled(CHANNEL) && reconciled(dm));
        assert_eq!(fixture.stored(CHANNEL), [("after".to_owned(), 0, 1)]);
        assert_eq!(fixture.stored(dm), [("hello bot".to_owned(), 0, 1)]);

        // Edits of older messages, over the gateway.
        let edited = |id: u64, channel: u64, content: &str| {
            let mut message = rest(&id.to_string(), channel, content, None);
            message["edited_timestamp"] = json!("2026-09-26T09:00:00Z");
            message
        };
        let history = gateway(&edited(FLOOR - 1, CHANNEL, "more history, edited"));
        assert_eq!(intake.handle(Work::Update(history)).unwrap(), Done::Ignored);
        let old_dm = edited(FLOOR + 5, dm, "an old DM, edited");
        assert_eq!(intake.handle(Work::Update(old_dm)).unwrap(), Done::Ignored);
        assert_eq!(fixture.stored(CHANNEL), [("after".to_owned(), 0, 1)]);
        assert_eq!(fixture.stored(dm), [("hello bot".to_owned(), 0, 1)]);

        let other = CHANNEL + 3;
        fixture.serve(
            other,
            vec![
                rest(&(FLOOR + 12).to_string(), other, "long ago", None),
                rest(&(FLOOR + 13).to_string(), other, "later", None),
            ],
        );
        let old = edited(FLOOR + 12, other, "long ago, edited");
        assert_eq!(intake.handle(Work::Update(old)).unwrap(), Done::Ignored);
        intake.handle(Work::Backfill).unwrap();
        assert!(fixture.stored(other).is_empty());
        assert!(!fixture.state.join("dms").join(other.to_string()).exists());
    }

    /// Coverage a pull asked for brought in below a channel's floor, before
    /// intake met the channel, does not move where intake begins.
    #[test]
    fn older_coverage_does_not_lower_a_floor() {
        let fixture = Fixture::new();
        let pulled = vec![
            rest(&(FLOOR - 5).to_string(), CHANNEL, "pulled", None),
            rest(&(FLOOR - 4).to_string(), CHANNEL, "pulled too", None),
        ];
        fixture.serve(CHANNEL, pulled.clone());
        fixture
            .discord
            .pull_channel(&CHANNEL.to_string(), None, &mut fixture.fake.clone())
            .unwrap();
        let mut later = pulled;
        later.extend([
            rest(&(FLOOR - 2).to_string(), CHANNEL, "history", None),
            rest(&(FLOOR - 1).to_string(), CHANNEL, "more history", None),
            rest(&(FLOOR + 1).to_string(), CHANNEL, "after", None),
        ]);
        fixture.serve(CHANNEL, later);
        let mut intake = fixture.intake(&[CHANNEL], false);
        intake.handle(Work::Backfill).unwrap();
        intake.handle(Work::Backfill).unwrap();
        assert_eq!(
            fixture.stored(CHANNEL),
            [
                ("pulled".to_owned(), 0, 1),
                ("pulled too".to_owned(), 0, 1),
                ("after".to_owned(), 0, 1)
            ]
        );
    }

    /// A pull from a floor that finds nothing to store still records where
    /// the channel is heard from, once: readers take what was sent from
    /// there on for news, whether intake stores it or `discord read` brings
    /// it in after no session heard it. A message at or below the floor is
    /// never stored with that record.
    #[test]
    fn a_floored_pull_records_where_its_channel_is_heard_from_once() {
        let fixture = Fixture::new();
        let pull = || {
            fixture
                .discord
                .pull_channel(&CHANNEL.to_string(), Some(FLOOR), &mut fixture.fake.clone())
                .unwrap()
        };
        let first = pull();
        assert_eq!(first.observations, 0);
        assert!(first.commit.is_some(), "the channel is recorded as heard");
        assert!(pull().commit.is_none(), "and only once");
        // Nor is a message at or below the floor ever stored with the record.
        let history = rest(&FLOOR.to_string(), CHANNEL, "history", None);
        let error = fixture
            .discord
            .observe(gateway(&history), FLOOR, &mut fixture.fake.clone())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("at or below where intake reads channel"),
            "{error:#}"
        );
        assert!(fixture.stored(CHANNEL).is_empty());
    }

    /// A floor that is there but holds no message id passes its channel
    /// over, on a backfill and live alike, instead of reading its history.
    #[test]
    fn an_unreadable_floor_passes_its_channel_over() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], true);
        let dm = CHANNEL + 2;
        for (kind, channel, floor) in [("channels", CHANNEL, "not a message id"), ("dms", dm, "")] {
            let directory = fixture.state.join(kind);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join(channel.to_string()), floor).unwrap();
        }
        for channel in [CHANNEL, dm] {
            fixture.serve(
                channel,
                vec![
                    rest(&(FLOOR - 1).to_string(), channel, "history", None),
                    rest(&(FLOOR + 1).to_string(), channel, "after", None),
                ],
            );
        }
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 2,
                failed: 2,
                more: false,
                unstored: 0
            }
        );
        let live = gateway(&rest(&(FLOOR + 2).to_string(), CHANNEL, "live", None));
        assert!(intake.handle(Work::Message(live)).is_err());
        let live_dm = rest(&(FLOOR + 3).to_string(), dm, "live DM", None);
        assert!(intake.handle(Work::Message(live_dm)).is_err());
        assert!(fixture.fake.pages.lock().unwrap().is_empty());
        assert!(fixture.stored(CHANNEL).is_empty());
        assert!(fixture.stored(dm).is_empty());
        assert_eq!(
            std::fs::read_to_string(fixture.state.join("channels").join(CHANNEL.to_string()))
                .unwrap(),
            "not a message id"
        );
    }

    /// A live write that failed is fetched again by its message id, even an
    /// edit of a message older than the recent page a backfill reconciles,
    /// and backfills go on until it is stored; one Discord no longer has is
    /// let go.
    #[test]
    fn a_failed_live_write_is_fetched_again_by_its_id() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let mut messages: Vec<Value> = (1..=160)
            .map(|n| rest(&(FLOOR + n).to_string(), CHANNEL, &format!("m{n}"), None))
            .collect();
        fixture.serve(CHANNEL, messages.clone());
        let caught_up = Done::Backfilled {
            channels: 1,
            failed: 0,
            more: false,
            unstored: 0,
        };
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up);

        // Message 101 is edited to carry a photo, and the live write fails
        // on the photo's expired URL.
        let mut edited = rest(
            &(FLOOR + 101).to_string(),
            CHANNEL,
            "m101, edited",
            Some("https://cdn.example/photo.png?ex=rest"),
        );
        edited["edited_timestamp"] = json!("2026-09-26T09:00:00Z");
        let mut live = gateway(&edited);
        live["attachments"][0]["url"] = json!("https://cdn.example/expired");
        assert!(intake.handle(Work::Update(live)).is_err());
        messages[100] = edited;
        fixture.serve(CHANNEL, messages);

        // Fetched again while the photo still cannot be had: not caught up.
        let photo = fixture
            .fake
            .attachments
            .lock()
            .unwrap()
            .remove("https://cdn.example/photo.png?ex=rest")
            .unwrap();
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 1
            }
        );
        fixture
            .fake
            .attachments
            .lock()
            .unwrap()
            .insert("https://cdn.example/photo.png?ex=rest".to_owned(), photo);
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up);
        assert!(fixture
            .stored(CHANNEL)
            .contains(&("m101, edited".to_owned(), 1, 1)));
        let fetched = || {
            fixture
                .fake
                .fetched
                .lock()
                .unwrap()
                .iter()
                .filter(|(channel, id)| *channel == CHANNEL.to_string() && *id == FLOOR + 101)
                .count()
        };
        assert_eq!(fetched(), 2);
        intake.handle(Work::Backfill).unwrap();
        assert_eq!(fetched(), 2, "a stored message is not fetched again");

        // A message whose write failed and that Discord then deleted.
        let mut gone = gateway(&rest(
            &(FLOOR + 161).to_string(),
            CHANNEL,
            "gone",
            Some("https://cdn.example/expired"),
        ));
        gone["attachments"][0]["url"] = json!("https://cdn.example/expired");
        assert!(intake.handle(Work::Message(gone)).is_err());
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up);
        assert!(std::fs::read_dir(fixture.state.join(UNSTORED))
            .unwrap()
            .next()
            .is_none());
    }

    /// A message kept to be fetched again in a channel intake no longer
    /// serves is let go without asking Discord, which may refuse that
    /// channel for good: the backfill catches up instead of repeating.
    #[test]
    fn a_kept_message_in_a_channel_no_longer_served_is_let_go() {
        struct Refusing {
            inner: Fake,
            refused: String,
        }
        impl Source for Refusing {
            fn page(&mut self, channel_id: &str, request: PageRequest) -> Result<Vec<Value>> {
                anyhow::ensure!(channel_id != self.refused, "403 Missing Access");
                self.inner.page(channel_id, request)
            }
            fn message(&mut self, channel_id: &str, message_id: u64) -> Result<Option<Value>> {
                anyhow::ensure!(channel_id != self.refused, "403 Missing Access");
                self.inner.message(channel_id, message_id)
            }
            fn attachment(&mut self, url: &str, limit: u64) -> Result<Vec<u8>> {
                self.inner.attachment(url, limit)
            }
        }
        let fixture = Fixture::new();
        let other = CHANNEL + 7;
        let mut intake = fixture.intake(&[CHANNEL, other], false);
        fixture.serve(
            CHANNEL,
            vec![rest(&(FLOOR + 1).to_string(), CHANNEL, "a", None)],
        );
        let mut live = gateway(&rest(
            &(FLOOR + 2).to_string(),
            other,
            "b",
            Some("https://cdn.example/expired"),
        ));
        live["attachments"][0]["url"] = json!("https://cdn.example/expired");
        assert!(intake.handle(Work::Message(live)).is_err());
        assert!(fixture
            .state
            .join(UNSTORED)
            .read_dir()
            .unwrap()
            .next()
            .is_some());
        let mut restarted = Intake::new(
            fixture.discord.clone(),
            Box::new(Refusing {
                inner: fixture.fake.clone(),
                refused: other.to_string(),
            }),
            vec![NonZeroU64::new(CHANNEL).unwrap()],
            false,
            fixture.state.clone(),
            FLOOR,
        );
        let caught_up = Done::Backfilled {
            channels: 1,
            failed: 0,
            more: false,
            unstored: 0,
        };
        assert_eq!(restarted.handle(Work::Backfill).unwrap(), caught_up);
        assert!(fixture
            .state
            .join(UNSTORED)
            .read_dir()
            .unwrap()
            .next()
            .is_none());
        assert!(!fixture
            .fake
            .pages
            .lock()
            .unwrap()
            .iter()
            .any(|(channel, _)| *channel == other.to_string()));
        assert!(!fixture
            .fake
            .fetched
            .lock()
            .unwrap()
            .iter()
            .any(|(channel, _)| *channel == other.to_string()));
        assert_eq!(restarted.handle(Work::Backfill).unwrap(), caught_up);
    }

    /// A live event intake cannot place, because its channel's floor cannot
    /// be read or kept, is kept by id like a failed write: an edit of an old
    /// message heard while the floor is unreadable, and the first message of
    /// a DM channel whose floor cannot be kept, which still begins it.
    #[test]
    fn a_live_event_whose_floor_cannot_be_had_is_fetched_again_by_its_id() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], true);
        let mut messages: Vec<Value> = (1..=160)
            .map(|n| rest(&(FLOOR + n).to_string(), CHANNEL, &format!("m{n}"), None))
            .collect();
        fixture.serve(CHANNEL, messages.clone());
        intake.handle(Work::Backfill).unwrap();
        let floor_file = fixture.state.join("channels").join(CHANNEL.to_string());
        let good = std::fs::read_to_string(&floor_file).unwrap();
        std::fs::write(&floor_file, "").unwrap();
        let mut edited = rest(&(FLOOR + 101).to_string(), CHANNEL, "m101, edited", None);
        edited["edited_timestamp"] = json!("2026-09-26T09:00:00Z");
        assert!(intake.handle(Work::Update(gateway(&edited))).is_err());
        messages[100] = edited;
        fixture.serve(CHANNEL, messages);

        // The DM state is a file where its directory belongs: no DM floor
        // can be kept.
        let dm = CHANNEL + 2;
        let first = rest(&(FLOOR + 170).to_string(), dm, "hello bot", None);
        fixture.serve(
            dm,
            vec![
                rest(&(FLOOR + 165).to_string(), dm, "an old DM", None),
                first.clone(),
            ],
        );
        let dms = fixture.state.join("dms");
        std::fs::write(&dms, "").unwrap();
        assert!(intake.handle(Work::Message(first)).is_err());
        assert_eq!(
            fixture.state.join(UNSTORED).read_dir().unwrap().count(),
            2,
            "both are kept by id"
        );

        // Still unreadable: nothing is read, and the backfill has not caught up.
        let Done::Backfilled {
            failed, unstored, ..
        } = intake.handle(Work::Backfill).unwrap()
        else {
            panic!("a backfill");
        };
        assert_eq!((failed, unstored), (2, 2));
        assert!(fixture
            .stored(CHANNEL)
            .iter()
            .all(|(content, _, _)| content != "m101, edited"));

        // Repaired: both are fetched by id and stored; the DM channel begins
        // with its first message, and the same backfill pulls it from there.
        std::fs::write(&floor_file, good).unwrap();
        std::fs::remove_file(&dms).unwrap();
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 2,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        assert!(fixture
            .stored(CHANNEL)
            .contains(&("m101, edited".to_owned(), 0, 1)));
        assert_eq!(fixture.stored(dm), [("hello bot".to_owned(), 0, 1)]);
        assert_eq!(
            std::fs::read_to_string(dms.join(dm.to_string())).unwrap(),
            (FLOOR + 169).to_string()
        );
    }

    /// The review's R1: a DM channel begins with the earliest message heard
    /// in it as new, whatever order its messages are handled in. Two first
    /// messages kept because no floor could be kept, the later one fetched
    /// again first; one kept while a later one is then stored live; and live
    /// messages the gateway delivers out of order. Every one is stored, the
    /// channel's older history none.
    #[test]
    fn the_earliest_new_message_of_a_dm_channel_begins_it_in_any_order() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[], true);
        let dms = fixture.state.join("dms");
        let unstored = fixture.state.join(UNSTORED);
        let floor_of = |dm: u64| {
            std::fs::read_to_string(dms.join(dm.to_string()))
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        // Discord's message ids are unique across channels: each DM channel
        // here has its own, `base` and `base + 1`, and an old DM before
        // them that is its history.
        let serve_dm = |dm: u64, base: u64, contents: [&str; 2]| {
            let mut messages = vec![rest(&(FLOOR + base - 5).to_string(), dm, "an old DM", None)];
            messages.extend(
                (base..)
                    .zip(contents)
                    .map(|(id, content)| rest(&(FLOOR + id).to_string(), dm, content, None)),
            );
            fixture.serve(dm, messages);
        };
        let caught_up = |channels| Done::Backfilled {
            channels,
            failed: 0,
            more: false,
            unstored: 0,
        };
        let both =
            |first: &str, second: &str| vec![(first.to_owned(), 0, 1), (second.to_owned(), 0, 1)];

        // Both first messages kept: no DM floor can be kept while the DM
        // state is a file where its directory belongs.
        let dm = CHANNEL + 2;
        serve_dm(dm, 170, ["hello bot", "are you there"]);
        std::fs::create_dir_all(&fixture.state).unwrap();
        std::fs::write(&dms, "").unwrap();
        for id in [170, 171] {
            let message = rest(&(FLOOR + id).to_string(), dm, "live", None);
            assert!(intake.handle(Work::Message(message)).is_err());
        }
        std::fs::remove_file(&dms).unwrap();
        // The later one is fetched again first: the earlier one's marker is
        // not there yet. It begins the channel, which the same backfill
        // pulls from there.
        let earlier = unstored.join(format!("{dm}-{}-{NEW_DM}", FLOOR + 170));
        let aside = fixture.state.join("aside");
        std::fs::rename(&earlier, &aside).unwrap();
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up(1));
        assert_eq!(fixture.stored(dm), [("are you there".to_owned(), 0, 1)]);
        assert_eq!(floor_of(dm), FLOOR + 170);
        std::fs::rename(&aside, &earlier).unwrap();
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up(1));
        assert_eq!(fixture.stored(dm), both("hello bot", "are you there"));
        assert_eq!(floor_of(dm), FLOOR + 169);
        assert!(unstored.read_dir().unwrap().next().is_none());

        // The first message kept, and the next one stored live before a
        // backfill fetches the first again.
        let dm = CHANNEL + 3;
        serve_dm(dm, 270, ["hello bot", "are you there"]);
        std::fs::rename(&dms, &aside).unwrap();
        std::fs::write(&dms, "").unwrap();
        let first = rest(&(FLOOR + 270).to_string(), dm, "hello bot", None);
        assert!(intake.handle(Work::Message(first)).is_err());
        std::fs::remove_file(&dms).unwrap();
        std::fs::rename(&aside, &dms).unwrap();
        let second = rest(&(FLOOR + 271).to_string(), dm, "are you there", None);
        assert_eq!(intake.handle(Work::Message(second)).unwrap(), Done::Stored);
        assert_eq!(floor_of(dm), FLOOR + 270);
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up(2));
        assert_eq!(fixture.stored(dm), both("hello bot", "are you there"));
        assert_eq!(floor_of(dm), FLOOR + 269);

        // Live messages out of order: the later one first.
        let dm = CHANNEL + 4;
        serve_dm(dm, 380, ["one", "two"]);
        for (id, content) in [(381, "two"), (380, "one")] {
            let message = rest(&(FLOOR + id).to_string(), dm, content, None);
            assert_eq!(intake.handle(Work::Message(message)).unwrap(), Done::Stored);
        }
        assert_eq!(floor_of(dm), FLOOR + 379);
        assert_eq!(fixture.stored(dm), both("one", "two"));

        // An edit is not heard as new: it lowers no floor.
        let mut edited = rest(&(FLOOR + 375).to_string(), dm, "an old DM, edited", None);
        edited["edited_timestamp"] = json!("2026-09-26T09:00:00Z");
        assert_eq!(intake.handle(Work::Update(edited)).unwrap(), Done::Ignored);
        assert_eq!(floor_of(dm), FLOOR + 379);
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up(3));
        for dm in [CHANNEL + 2, CHANNEL + 3, CHANNEL + 4] {
            assert_eq!(fixture.stored(dm).len(), 2, "no history of {dm}");
        }
    }

    /// A kept new message of a DM channel is marked so by its marker's name,
    /// on an empty file: nothing written after the file is created, which a
    /// full disk or a crash could cut short, decides it. So it still begins
    /// its channel once a later message, stored live first, set the floor
    /// above it; and an edit of it kept as well does not unmark it.
    #[test]
    fn a_kept_new_dm_is_marked_by_its_name_alone() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[], true);
        let dms = fixture.state.join("dms");
        let unstored = fixture.state.join(UNSTORED);
        let dm = CHANNEL + 2;
        let first = rest(&(FLOOR + 170).to_string(), dm, "hello bot", None);
        let second = rest(&(FLOOR + 171).to_string(), dm, "are you there", None);
        fixture.serve(
            dm,
            vec![
                rest(&(FLOOR + 165).to_string(), dm, "an old DM", None),
                first.clone(),
                second.clone(),
            ],
        );

        // No DM floor can be kept while the DM state is a file where its
        // directory belongs: the first message is kept as new, and an edit
        // of it is kept as well.
        std::fs::create_dir_all(&fixture.state).unwrap();
        std::fs::write(&dms, "").unwrap();
        assert!(intake.handle(Work::Message(first.clone())).is_err());
        assert!(intake.handle(Work::Update(first)).is_err());
        let new = unstored.join(format!("{dm}-{}-{NEW_DM}", FLOOR + 170));
        let edit = unstored.join(format!("{dm}-{}", FLOOR + 170));
        assert_eq!(std::fs::metadata(&new).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(&edit).unwrap().len(), 0);

        // Repaired, and the next message is stored live before any backfill:
        // it sets the floor at the kept one.
        std::fs::remove_file(&dms).unwrap();
        assert_eq!(intake.handle(Work::Message(second)).unwrap(), Done::Stored);
        let floor_of = || {
            std::fs::read_to_string(dms.join(dm.to_string()))
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        assert_eq!(floor_of(), FLOOR + 170);

        // Fetched again as new, the kept one lowers the floor and is stored;
        // both markers are gone, and none of the history is stored.
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        assert_eq!(
            fixture.stored(dm),
            [
                ("hello bot".to_owned(), 0, 1),
                ("are you there".to_owned(), 0, 1)
            ]
        );
        assert_eq!(floor_of(), FLOOR + 169);
        assert!(unstored.read_dir().unwrap().next().is_none());
    }

    /// A DM channel as Discord has it after a gateway gap no session resumed:
    /// an old DM (its history), then `m170` through `m{through}`, of which
    /// intake hears only what a test hands it.
    fn serve_gap(fixture: &Fixture, dm: u64, through: u64) {
        let mut messages = vec![rest(&(FLOOR + 165).to_string(), dm, "an old DM", None)];
        messages.extend(
            (170..=through).map(|n| rest(&(FLOOR + n).to_string(), dm, &format!("m{n}"), None)),
        );
        fixture.serve(dm, messages);
    }

    /// `m{n}` for each n, as [`Fixture::stored`] lists them.
    fn gap(ids: std::ops::RangeInclusive<u64>) -> Vec<(String, usize, usize)> {
        ids.map(|n| (format!("m{n}"), 0, 1)).collect()
    }

    /// Whether a page of `channel` was asked for from right after `after`.
    fn pulled_after(fixture: &Fixture, channel: u64, after: u64) -> bool {
        fixture
            .fake
            .pages
            .lock()
            .unwrap()
            .iter()
            .any(|(id, request)| *id == channel.to_string() && request.after == Some(after))
    }

    /// Keep the first message of `dm`, `m170`, by id: no DM floor can be
    /// kept while the DM state is a file where its directory belongs.
    fn keep_first(fixture: &Fixture, intake: &mut Intake, dm: u64) {
        let dms = fixture.state.join("dms");
        std::fs::create_dir_all(&fixture.state).unwrap();
        std::fs::write(&dms, "").unwrap();
        let first = rest(&(FLOOR + 170).to_string(), dm, "m170", None);
        assert!(intake.handle(Work::Message(first)).is_err());
        std::fs::remove_file(&dms).unwrap();
    }

    /// The review's P2, a DM channel begun: its first message is kept, and
    /// the messages after it were sent in a gateway gap no session resumed,
    /// so none of them was heard. The channel has no floor until a backfill
    /// fetches the kept message again, and that backfill pulls the channel
    /// from the floor it began before it says it caught up.
    #[test]
    fn a_dm_channel_a_kept_message_begins_is_pulled_before_caught_up() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[], true);
        let dm = CHANNEL + 2;
        serve_gap(&fixture, dm, 179);
        keep_first(&fixture, &mut intake, dm);
        assert!(!fixture.state.join("dms").exists());

        // The backfill that says it caught up has stored the gap.
        let done = intake.handle(Work::Backfill).unwrap();
        assert_eq!(fixture.stored(dm), gap(170..=179));
        assert_eq!(
            done,
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        assert_eq!(
            std::fs::read_to_string(fixture.state.join("dms").join(dm.to_string())).unwrap(),
            (FLOOR + 169).to_string()
        );
        assert!(pulled_after(&fixture, dm, FLOOR + 169));
    }

    /// The review's P2, a DM floor lowered: the first message is kept, the
    /// session comes back and hears a later one, which begins the channel
    /// above it, and a backfill pulls the channel from there while the kept
    /// one cannot yet lower the floor, so coverage reaches past the gap. The
    /// backfill that fetches the kept message again and lowers the floor
    /// pulls the channel from the lowered floor before it says it caught up.
    #[test]
    fn a_dm_floor_a_kept_message_lowers_is_pulled_before_caught_up() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[], true);
        let dm = CHANNEL + 2;
        serve_gap(&fixture, dm, 180);
        keep_first(&fixture, &mut intake, dm);
        let later = rest(&(FLOOR + 180).to_string(), dm, "m180", None);
        assert_eq!(intake.handle(Work::Message(later)).unwrap(), Done::Stored);
        let dms = fixture.state.join("dms");
        let floor = dms.join(dm.to_string());
        assert_eq!(
            std::fs::read_to_string(&floor).unwrap(),
            (FLOOR + 179).to_string()
        );

        // No floor can be written, for any user, while a directory stands
        // where one is staged: the kept message stays kept, and the channel
        // is pulled from 179.
        let staging = dms.join(format!(".{dm}"));
        std::fs::create_dir(&staging).unwrap();
        let done = intake.handle(Work::Backfill);
        std::fs::remove_dir(&staging).unwrap();
        assert_eq!(
            done.unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 1
            }
        );
        assert!(pulled_after(&fixture, dm, FLOOR + 179));
        assert_eq!(fixture.stored(dm), gap(180..=180));

        // The backfill that says it caught up has stored the gap.
        let done = intake.handle(Work::Backfill).unwrap();
        assert_eq!(fixture.stored(dm), gap(170..=180));
        assert_eq!(
            done,
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        assert_eq!(
            std::fs::read_to_string(&floor).unwrap(),
            (FLOOR + 169).to_string()
        );
        assert!(pulled_after(&fixture, dm, FLOOR + 169));
    }

    /// While the bot's account cannot be recorded nothing is pulled or
    /// fetched again, and the backfill has not caught up though there is no
    /// channel to pull yet: not with nothing kept, where the account alone
    /// is what failed, and not with a kept message, which is still not
    /// stored besides.
    #[test]
    fn a_backfill_that_cannot_record_the_account_has_not_caught_up() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[], true);
        let dm = CHANNEL + 2;
        serve_gap(&fixture, dm, 171);

        // The signing key is gone, so nothing can be written, by any user:
        // a key is loaded, never made, on a write.
        let key = fixture._directory.path().join("intake.key");
        let aside = fixture._directory.path().join("intake.key.aside");
        std::fs::rename(&key, &aside).unwrap();
        let account = intake.handle(Work::Account("100000000000000800".to_owned()));
        let alone = intake.handle(Work::Backfill);
        keep_first(&fixture, &mut intake, dm);
        let kept = intake.handle(Work::Backfill);
        std::fs::rename(&aside, &key).unwrap();
        assert!(account.is_err());
        assert_eq!(
            alone.unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 1,
                more: false,
                unstored: 0
            }
        );
        assert_eq!(
            kept.unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 1,
                more: false,
                unstored: 1
            }
        );
        assert!(fixture.fake.fetched.lock().unwrap().is_empty());
        assert!(fixture.fake.pages.lock().unwrap().is_empty());

        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        assert_eq!(fixture.stored(dm), gap(170..=171));
    }

    /// The review's R2: Discord answers a channel whose history the bot may
    /// not read with empty pages, so an empty answer does not say a kept
    /// message is gone. While the permission is missing the message stays
    /// kept and the backfill has not caught up; once it is back, the message
    /// is fetched by its id and stored, though no page a backfill reads
    /// reaches back to it.
    #[test]
    fn a_kept_message_outlives_a_channel_whose_history_cannot_be_read() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let mut messages: Vec<Value> = (1..=160)
            .map(|n| rest(&(FLOOR + n).to_string(), CHANNEL, &format!("m{n}"), None))
            .collect();
        fixture.serve(CHANNEL, messages.clone());
        let caught_up = Done::Backfilled {
            channels: 1,
            failed: 0,
            more: false,
            unstored: 0,
        };
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up);

        // An edit of an older message whose live write fails.
        let mut edited = rest(
            &(FLOOR + 101).to_string(),
            CHANNEL,
            "m101, edited",
            Some("https://cdn.example/photo.png?ex=rest"),
        );
        edited["edited_timestamp"] = json!("2026-09-26T09:00:00Z");
        let mut live = gateway(&edited);
        live["attachments"][0]["url"] = json!("https://cdn.example/expired");
        assert!(intake.handle(Work::Update(live)).is_err());
        messages[100] = edited;
        fixture.serve(CHANNEL, messages);

        // Read Message History is taken away.
        fixture
            .fake
            .unreadable
            .lock()
            .unwrap()
            .insert(CHANNEL.to_string());
        let marker = fixture
            .state
            .join(UNSTORED)
            .join(format!("{CHANNEL}-{}", FLOOR + 101));
        for _ in 0..2 {
            assert_eq!(
                intake.handle(Work::Backfill).unwrap(),
                Done::Backfilled {
                    channels: 1,
                    failed: 0,
                    more: false,
                    unstored: 1
                }
            );
            assert!(marker.exists(), "the kept message stays kept");
        }

        // It is given back.
        fixture.fake.unreadable.lock().unwrap().clear();
        assert_eq!(intake.handle(Work::Backfill).unwrap(), caught_up);
        assert!(fixture
            .stored(CHANNEL)
            .contains(&("m101, edited".to_owned(), 1, 1)));
        assert!(!marker.exists());
    }

    /// DM channels that cannot be listed are a backfill that failed, not one
    /// that caught up: it is tried again.
    #[test]
    fn dm_channels_that_cannot_be_listed_fail_the_backfill() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[], true);
        let dm = CHANNEL + 2;
        let heard = rest(&(FLOOR + 10).to_string(), dm, "hello bot", None);
        fixture.serve(dm, vec![heard.clone()]);
        assert_eq!(intake.handle(Work::Message(heard)).unwrap(), Done::Stored);
        // A file where the DM state's directory belongs cannot be listed by
        // any user.
        let dms = fixture.state.join("dms");
        let aside = fixture.state.join("dms.aside");
        std::fs::rename(&dms, &aside).unwrap();
        std::fs::write(&dms, "").unwrap();
        let done = intake.handle(Work::Backfill);
        std::fs::remove_file(&dms).unwrap();
        std::fs::rename(&aside, &dms).unwrap();
        assert_eq!(
            done.unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 1,
                more: false,
                unstored: 0
            }
        );
    }

    /// A gap far longer than one page (a long outage) closes in one
    /// backfill, and every message in it is stored.
    #[test]
    fn a_long_gap_is_closed_by_one_backfill() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let messages: Vec<Value> = (1..=350)
            .map(|n| rest(&(FLOOR + n).to_string(), CHANNEL, &format!("m{n}"), None))
            .collect();
        fixture.serve(CHANNEL, messages[..1].to_vec());
        intake.handle(Work::Backfill).unwrap();
        assert_eq!(fixture.stored(CHANNEL).len(), 1);
        fixture.serve(CHANNEL, messages);
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 1,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        assert_eq!(fixture.stored(CHANNEL).len(), 350);
    }

    #[test]
    fn failures_bring_the_next_backfill_forward_and_back_off() {
        let start = Instant::now();
        let mut retry = Retry::default();
        retry.soon(start);
        assert_eq!(retry.due, Some(start + RETRY_FIRST));
        // More failed writes do not push it further away.
        retry.soon(start + Duration::from_secs(30));
        assert_eq!(retry.due, Some(start + RETRY_FIRST));
        let mut waits = Vec::new();
        for _ in 0..6 {
            retry.again(start);
            waits.push((retry.due.unwrap() - start).as_secs());
        }
        assert_eq!(waits, [60, 120, 240, 480, 900, 900]);
        retry.caught_up();
        assert_eq!(retry.due, None);

        // A due backfill arrives as work when nothing else does.
        let (sender, inbox) = std::sync::mpsc::channel();
        retry.due = Some(Instant::now());
        assert!(matches!(retry.next(&inbox, None), Some(Work::Backfill)));
        assert_eq!(retry.due, None);
        sender.send(Work::Account("1".to_owned())).unwrap();
        assert!(matches!(retry.next(&inbox, None), Some(Work::Account(_))));
        // With exclusive voice to apply, an idle wait ends in a tick.
        assert!(matches!(
            retry.next(&inbox, Some(Duration::from_millis(5))),
            Some(Work::ExclusiveTick)
        ));
        drop(sender);
        assert!(retry.next(&inbox, None).is_none());
    }

    /// Discord that takes its time: every page request waits.
    struct Slow;

    impl Source for Slow {
        fn page(&mut self, _: &str, _: PageRequest) -> Result<Vec<Value>> {
            std::thread::sleep(Duration::from_secs(3));
            Ok(Vec::new())
        }

        fn message(&mut self, _: &str, _: u64) -> Result<Option<Value>> {
            std::thread::sleep(Duration::from_secs(3));
            Ok(None)
        }

        fn attachment(&mut self, _: &str, _: u64) -> Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn stopping_is_bounded_while_a_backfill_runs() {
        let fixture = Fixture::new();
        let intake = Intake::new(
            fixture.discord.clone(),
            Box::new(Slow),
            vec![NonZeroU64::new(CHANNEL).unwrap()],
            false,
            fixture.state.clone(),
            FLOOR,
        );
        let mut worker = start(intake);
        worker.send(Work::Backfill);
        worker.send(Work::Backfill);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stopping = Instant::now();
        worker.stop(Duration::from_millis(200)).await;
        assert!(stopping.elapsed() < Duration::from_secs(1));
    }

    /// A new message with a voice recording is stored, attachment and all,
    /// and then its recording, read back out of the pile and decoded, goes
    /// to hearing as a voice message of its author in its channel, at the
    /// moment it was sent. An edit is not heard again, nor is a picture.
    #[cfg(feature = "discord-hearing")]
    #[test]
    fn a_voice_message_goes_to_be_heard_once_it_is_stored() {
        use super::super::voice_message::{self, VoiceMessage};
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let (post, heard) = std::sync::mpsc::channel::<VoiceMessage>();
        intake.hear_voice_messages(post, [AUTHOR.parse().unwrap()].into());
        let url = "https://cdn.example/voice-message.ogg?ex=gateway";
        fixture.fake.attachments.lock().unwrap().insert(
            url.to_owned(),
            voice_message::tests::ogg_opus_sine(2.0, 440.0, 10),
        );
        let id = "100000000000000601";
        let mut message = rest(id, CHANNEL, "", None);
        message["guild_id"] = json!(GUILD);
        message["flags"] = json!(8192);
        message["attachments"] = json!([{
            "id": "100000000000000609", "url": url, "filename": "voice-message.ogg",
            "content_type": "audio/ogg", "size": 4000, "duration_secs": 2.0,
            "waveform": "AAAA"
        }]);
        assert_eq!(
            intake.handle(Work::Message(message.clone())).unwrap(),
            Done::Stored
        );
        assert_eq!(fixture.stored(CHANNEL), [(String::new(), 1, 1)]);
        let voice = heard.try_recv().expect("the recording goes to be heard");
        assert_eq!(
            (voice.channel, voice.user, voice.start_ms),
            (
                CHANNEL,
                AUTHOR.parse().unwrap(),
                voice_message::sent_ms(id.parse().unwrap())
            )
        );
        assert_eq!(voice.samples.len(), 2 * voice_message::RATE);
        let (attachment, _) = fixture
            .discord
            .attachment_bytes("100000000000000609", "voice-message.ogg")
            .unwrap()
            .expect("the recording is stored");
        assert_eq!(voice.attachment, attachment, "the stored attachment");
        assert!(heard.try_recv().is_err(), "one recording, heard once");
        // Its transcript, heard, is stored as a message of its author in its
        // channel, with the recording as its attachment and no audio again.
        let utterance = Utterance {
            channel: voice.channel,
            user: voice.user,
            start_ms: voice.start_ms,
            transcript: "so happy".to_owned(),
            wav: Vec::new(),
            attachment: Some(voice.attachment),
            speaker: None,
        };
        assert_eq!(
            intake.handle(Work::Utterance(utterance)).unwrap(),
            Done::Stored
        );
        let mut stored = fixture.stored(CHANNEL);
        stored.sort();
        assert_eq!(
            stored,
            [(String::new(), 1, 1), ("so happy".to_owned(), 1, 1)]
        );

        message["edited_timestamp"] = json!("2026-09-26T08:01:00Z");
        intake.handle(Work::Update(message)).unwrap();
        assert!(heard.try_recv().is_err(), "an edit is not heard again");

        fixture.fake.attachments.lock().unwrap().insert(
            "https://cdn.example/photo.png?ex=rest".to_owned(),
            b"\x89PNG".to_vec(),
        );
        let picture = rest(
            "100000000000000602",
            CHANNEL,
            "look",
            Some("https://cdn.example/photo.png?ex=rest"),
        );
        assert_eq!(intake.handle(Work::Message(picture)).unwrap(), Done::Stored);
        assert!(heard.try_recv().is_err(), "a picture is not heard");
    }

    /// A new message of `CHANNEL` by `author` with `recordings` ogg
    /// attachments (each a 1 s sine, fetchable from the fake CDN), flagged
    /// as Discord's voice message when `flagged`.
    #[cfg(feature = "discord-hearing")]
    fn voice_message(
        fixture: &Fixture,
        id: &str,
        author: &str,
        flagged: bool,
        recordings: usize,
    ) -> Value {
        let mut message = rest(id, CHANNEL, "", None);
        message["guild_id"] = json!(GUILD);
        message["author"]["id"] = json!(author);
        if flagged {
            message["flags"] = json!(8192);
        }
        let attachments: Vec<Value> = (0..recordings)
            .map(|index| {
                let url = format!("https://cdn.example/{id}-{index}.ogg?ex=gateway");
                fixture.fake.attachments.lock().unwrap().insert(
                    url.clone(),
                    super::super::voice_message::tests::ogg_opus_sine(1.0, 440.0, 10),
                );
                json!({
                    "id": format!("{id}{index}"), "url": url,
                    "filename": format!("voice-message-{index}.ogg"),
                    "content_type": "audio/ogg", "size": 4000, "duration_secs": 1.0
                })
            })
            .collect();
        message["attachments"] = json!(attachments);
        message
    }

    /// An ogg file posted as an attachment, without Discord's voice message
    /// flag, is stored and not heard: nothing says whose speech it holds.
    #[cfg(feature = "discord-hearing")]
    #[test]
    fn an_ogg_attachment_without_the_voice_message_flag_is_not_heard() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let (post, heard) = std::sync::mpsc::channel();
        intake.hear_voice_messages(post, [AUTHOR.parse().unwrap()].into());
        let message = voice_message(&fixture, "100000000000000611", AUTHOR, false, 1);
        assert_eq!(intake.handle(Work::Message(message)).unwrap(), Done::Stored);
        assert_eq!(fixture.stored(CHANNEL), [(String::new(), 1, 1)]);
        assert!(heard.try_recv().is_err(), "an unflagged ogg is not heard");
    }

    /// Only the voice messages of the authors hearing was given are heard;
    /// given nobody, nobody's is. Every message is stored either way.
    #[cfg(feature = "discord-hearing")]
    #[test]
    fn a_voice_message_from_an_author_not_allowed_is_not_heard() {
        let other = "100000000000000499";
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let (post, heard) = std::sync::mpsc::channel();
        intake.hear_voice_messages(post, [AUTHOR.parse().unwrap()].into());
        let message = voice_message(&fixture, "100000000000000621", other, true, 1);
        assert_eq!(intake.handle(Work::Message(message)).unwrap(), Done::Stored);
        assert!(heard.try_recv().is_err(), "somebody else's is not heard");
        let message = voice_message(&fixture, "100000000000000622", AUTHOR, true, 1);
        assert_eq!(intake.handle(Work::Message(message)).unwrap(), Done::Stored);
        assert_eq!(
            heard.try_recv().unwrap().user,
            AUTHOR.parse::<u64>().unwrap()
        );

        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let (post, heard) = std::sync::mpsc::channel();
        intake.hear_voice_messages(post, Default::default());
        let message = voice_message(&fixture, "100000000000000623", AUTHOR, true, 1);
        assert_eq!(intake.handle(Work::Message(message)).unwrap(), Done::Stored);
        assert!(heard.try_recv().is_err(), "given nobody, nobody is heard");
    }

    /// A voice message carries one recording (Discord allows no more); were
    /// a flagged message to carry two, only the first is heard, so one
    /// message is one utterance at the moment it was sent.
    #[cfg(feature = "discord-hearing")]
    #[test]
    fn only_the_first_recording_of_a_voice_message_is_heard() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        let (post, heard) = std::sync::mpsc::channel();
        intake.hear_voice_messages(post, [AUTHOR.parse().unwrap()].into());
        let message = voice_message(&fixture, "100000000000000631", AUTHOR, true, 2);
        assert_eq!(intake.handle(Work::Message(message)).unwrap(), Done::Stored);
        assert!(heard.try_recv().is_ok(), "the first is heard");
        assert!(heard.try_recv().is_err(), "the second is not");
    }

    /// An utterance heard from a stored recording is kept, when it cannot
    /// be stored, with the recording's attachment id instead of audio.
    #[test]
    fn a_kept_voice_message_names_its_recording() {
        let directory = tempfile::tempdir().unwrap();
        let recording = triblespace::prelude::Id::new([7; 16]).unwrap();
        keep_utterance(
            directory.path(),
            &Utterance {
                channel: CHANNEL,
                user: AUTHOR.parse().unwrap(),
                start_ms: 1_790_000_000_000,
                transcript: "so happy".to_owned(),
                wav: Vec::new(),
                attachment: Some(recording),
                speaker: None,
            },
        );
        let name = format!("{CHANNEL}-{AUTHOR}-1790000000000");
        assert_eq!(
            std::fs::read_to_string(directory.path().join(format!("{name}.attachment"))).unwrap(),
            format!("{recording:X}\n")
        );
        assert!(!directory.path().join(format!("{name}.wav")).exists());
        assert_eq!(
            std::fs::read_to_string(directory.path().join(format!("{name}.txt"))).unwrap(),
            "so happy"
        );
    }

    #[test]
    fn the_bot_account_is_recorded() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], false);
        assert_eq!(
            intake
                .handle(Work::Account("100000000000000800".to_owned()))
                .unwrap(),
            Done::Recorded
        );
        assert!(intake
            .handle(Work::Account("not a snowflake".to_owned()))
            .is_err());
    }

    /// Something said in the voice channel is stored as a message there,
    /// once however often it comes, and the channel is heard from the first
    /// time; a write that fails keeps the transcript and the audio in the
    /// state directory, since nothing can fetch them again.
    #[test]
    fn an_utterance_is_stored_once_or_kept_when_it_cannot_be() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[], false);
        assert_eq!(
            intake.intents(),
            0,
            "hearing alone asks for no message intent"
        );
        let voice = CHANNEL + 5;
        let utterance = Utterance {
            channel: voice,
            user: AUTHOR.parse().unwrap(),
            start_ms: 1_790_000_000_000,
            transcript: "can you hear me?".to_owned(),
            wav: b"RIFF and the rest".to_vec(),
            attachment: None,
            speaker: None,
        };
        for _ in 0..2 {
            assert_eq!(
                intake.handle(Work::Utterance(utterance.clone())).unwrap(),
                Done::Stored
            );
        }
        assert_eq!(
            fixture.stored(voice),
            [("can you hear me?".to_owned(), 0, 1)]
        );
        assert_eq!(
            std::fs::read_to_string(fixture.state.join(VOICE).join(voice.to_string())).unwrap(),
            FLOOR.to_string(),
            "the voice channel is heard from where intake began"
        );
        assert!(!fixture.state.join(UNSTORED_SPEECH).exists());

        // A pile that cannot be written.
        let mut broken = Intake::new(
            Discord::new(fixture.state.join("no.pile"), None),
            Box::new(fixture.fake.clone()),
            Vec::new(),
            false,
            fixture.state.clone(),
            FLOOR,
        );
        let later = Utterance {
            start_ms: 1_790_000_005_000,
            ..utterance
        };
        assert!(broken.handle(Work::Utterance(later.clone())).is_err());
        let kept = fixture.state.join(UNSTORED_SPEECH);
        let name = format!("{voice}-{AUTHOR}-1790000005000");
        assert_eq!(
            std::fs::read_to_string(kept.join(format!("{name}.txt"))).unwrap(),
            later.transcript
        );
        assert_eq!(
            std::fs::read(kept.join(format!("{name}.wav"))).unwrap(),
            later.wav
        );
        assert_eq!(
            std::fs::read_dir(&kept).unwrap().count(),
            2,
            "nothing half kept"
        );
    }

    /// Somebody coming into or leaving the voice channel is stored there,
    /// once however often it comes, heard from the floor utterances are, and
    /// `discord read` presents it as what happened, beside what was said
    /// there: never as something the member said or wrote.
    #[test]
    fn a_presence_change_is_stored_and_read_as_an_event() {
        use crate::discord::{render, Presence, PresenceChange};
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[], false);
        let voice = CHANNEL + 5;
        let user = AUTHOR.parse().unwrap();
        let change = |presence, seen_ms| PresenceChange {
            channel: voice,
            user,
            name: Some("Ada".to_owned()),
            presence,
            seen_ms,
        };
        let joined = change(Presence::Joined, 1_790_000_000_000);
        for _ in 0..2 {
            assert_eq!(
                intake.handle(Work::Presence(joined.clone())).unwrap(),
                Done::Stored
            );
        }
        let utterance = Utterance {
            channel: voice,
            user,
            start_ms: 1_790_000_001_000,
            transcript: "can you hear me?".to_owned(),
            wav: b"RIFF and the rest".to_vec(),
            attachment: None,
            speaker: None,
        };
        assert_eq!(
            intake.handle(Work::Utterance(utterance)).unwrap(),
            Done::Stored
        );
        assert_eq!(
            intake
                .handle(Work::Presence(change(Presence::Left, 1_790_000_002_000)))
                .unwrap(),
            Done::Stored
        );
        assert_eq!(
            std::fs::read_to_string(fixture.state.join(VOICE).join(voice.to_string())).unwrap(),
            FLOOR.to_string(),
            "the voice channel is heard from where intake began"
        );

        let history = fixture
            .discord
            .read(ReadOptions {
                channel_id: Some(voice.to_string()),
                limit: 0,
                ..ReadOptions::default()
            })
            .unwrap();
        let mut rendered = String::new();
        let mut collect = |part: crate::out::Part| -> Result<()> {
            if let crate::out::Part::Text { text } = part {
                rendered.push_str(&text);
            }
            Ok(())
        };
        render::history(&history, &mut crate::out::Out::new(&mut collect)).unwrap();
        let lines: Vec<&str> = rendered
            .lines()
            .map(|line| line.split_once("] ").unwrap().1)
            .collect();
        assert_eq!(
            lines,
            [
                "Ada joined the voice channel",
                "Ada: can you hear me?",
                "Ada left the voice channel",
            ],
            "{rendered}"
        );
    }

    /// When Discord refuses the message intents but hearing goes on, intake
    /// stores no more messages and pulls nothing.
    #[test]
    fn no_messages_leaves_only_utterances() {
        let fixture = Fixture::new();
        let mut intake = fixture.intake(&[CHANNEL], true);
        assert_eq!(intake.handle(Work::NoMessages).unwrap(), Done::Recorded);
        let message = rest("100000000000000901", CHANNEL, "hello", None);
        assert_eq!(
            intake.handle(Work::Message(gateway(&message))).unwrap(),
            Done::Ignored
        );
        assert_eq!(
            intake.handle(Work::Backfill).unwrap(),
            Done::Backfilled {
                channels: 0,
                failed: 0,
                more: false,
                unstored: 0
            }
        );
        assert!(fixture.fake.pages.lock().unwrap().is_empty());
    }
}
