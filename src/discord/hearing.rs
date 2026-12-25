//! What the voice connection of `discord live` hears: the speech of everybody
//! in the voice channel but the bot itself, cut into utterances, transcribed,
//! and stored with its audio as messages in the voice channel, each under the
//! user who said it.
//!
//! songbird's receive path decodes every speaker's audio to 16 kHz mono and
//! hands it over once per 20 ms tick, keyed by SSRC; Discord says whose SSRC
//! is whose as each user starts speaking. The handler on the driver ([`Ears`])
//! maps the SSRCs Discord names, never the bot's own (which the driver learns
//! as it connects), and copies their audio out of a tick into a channel before
//! it returns; an SSRC Discord names nobody for is never heard. A thread of
//! its own ([`Listener`]) runs the energy segmenter `hear` uses on each heard
//! user's stream (Discord clients stop sending during silence, and a silent
//! tick counts as 20 ms of zeros), and transcribes every utterance with
//! `mary::hear`'s Voxtral streaming transcriber on CUDA while it is spoken;
//! the transcriber loads once, before the first one ([`Transcribe`] is the
//! seam its backend changes behind). An utterance ends after
//! [`END_SILENCE_MS`] of silence, or after [`SENTENCE_SILENCE_MS`] when the
//! words heard so far end a sentence. The utterance goes to intake, the one
//! writer of the discord collection ([`super::intake::Work::Utterance`]), and
//! is kept in the state directory, transcript and audio, when that write
//! fails or intake is gone.
//!
//! A sentence does not wait for the silence: once the words heard so far go
//! on past its end, it goes to intake at once, text only
//! ([`super::intake::Work::Sentence`]), while the utterance it belongs to
//! goes on and is stored whole when it closes, that sentence included. A
//! listener therefore has everything but the last sentence when the speaker
//! stops. The transcriber says when it wrote a word, not where in the audio
//! the word was, so the utterance is never cut at a sentence.
//!
//! A voice message (Discord's recorded audio message, in a text channel or
//! a DM, of an author `live --hear-voice-messages-from` names) is heard by
//! the same segmenter and transcriber: intake decodes it and hands it here
//! ([`super::voice_message::VoiceMessage`]); it is cut where its speaker
//! pauses ([`cut`]), and its pieces are transcribed one at a time between
//! moments, while no utterance is being recognized, so the call is heard
//! between them. The words of all of them go to intake as one utterance of
//! its author in its own channel, at the moment it was sent, linked to the
//! stored recording rather than storing its audio again ([`Pieces`]). Heard
//! uncut, a 66 s recording lost its last 25 s (2026-10-31).
//!
//! Logs carry who, where, when and how much, never what was said.
//!
//! Built with the `discord-hearing` feature.

use super::intake::{self, Inbox, Work};
use super::voice_message::VoiceMessage;
use crate::discord::{Sentence, Utterance};
use crate::hear::segmenter::{Segment, Segmenter, VadConfig};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

/// The rate everything here runs at: the rate Voxtral hears, which songbird
/// decodes to ([`decode_mode`]), the segmenter cuts at, and the audio is kept
/// at.
pub const RATE: usize = mary::models::voxtral::config::SAMPLE_RATE;
/// Samples in one 20 ms voice tick at [`RATE`].
const TICK: usize = RATE / 50;
/// A heard user's stream that went this long without a tick (its SSRC
/// unknown meanwhile) ends, and what comes after begins a new one, so an
/// utterance's time is never taken from a clock that stood still.
const GAP_MS: u64 = 1_000;
/// Silence that ends a Discord utterance. It was 1 200 ms so that ordinary
/// pauses stayed inside one utterance; JP, 2026-10-10, preferred hearing the
/// end of a sentence sooner: "worst case, we just kind of schedule a new one
/// right after that one, and then you get them both". Retained tail, preroll,
/// max duration and explicit close rules stay unchanged.
const END_SILENCE_MS: usize = 800;
/// Silence that ends a Discord utterance whose words so far end like a
/// finished sentence ([`ends_sentence`]). JP, 2026-10-10: publish a finished
/// sentence after a short pause and keep waiting the full
/// [`END_SILENCE_MS`] only for an unfinished one; a long thought then
/// arrives as several messages, one per sentence, and the listener decides
/// whether the speaker is done. Never sooner than the transcriber can have
/// written the last word down ([`Transcribe::settle_ms`]), so a sentence
/// end it wrote earlier cannot pass for the end of what was said last.
const SENTENCE_SILENCE_MS: usize = 300;
/// How long the hearing thread waits for a voice tick before it looks for a
/// voice message: Discord sends no ticks while nobody is in the call.
const VOICE_MESSAGE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// What hearing runs with.
pub struct Config {
    /// The pile whose model collection (`TRIBLESPACE_COLLECTION_MODELS`)
    /// holds Voxtral's `nvfp4` root and its tokenizer.
    pub pile: PathBuf,
    /// Optional already-open shared storage (for in-process hosts such as
    /// `erlkonig-owner`) so Voxtral loads its weights from the host's single
    /// open pile and workspace `models` route.
    pub storage: Option<crate::storage::Storage>,
    /// Where an utterance intake cannot take is kept.
    pub unstored: PathBuf,
    /// Voice messages intake decoded, to transcribe as they come
    /// ([`super::voice_message`]).
    pub voice_messages: Option<mpsc::Receiver<VoiceMessage>>,
    /// Whose voice messages are heard: nobody's when empty.
    pub voice_messages_from: std::collections::BTreeSet<u64>,
    /// Optional shared voice activity signal for co-resident background GPU workers.
    pub activity: Option<Arc<super::live::VoiceActivity>>,
    /// Optional shared speech/hearing worker health signal for embedding hosts.
    pub media_health: Option<Arc<super::live::MediaHealth>>,
}

/// The songbird decoding hearing needs: mono at [`RATE`], as 16-bit samples
/// the [`Listener`] turns into f32.
pub fn decode_mode() -> songbird::driver::DecodeMode {
    songbird::driver::DecodeMode::Decode(songbird::driver::DecodeConfig::new(
        songbird::driver::Channels::Mono,
        songbird::driver::SampleRate::Hz16000,
    ))
}

/// Start hearing on `driver`, which must decode with [`decode_mode`]: the
/// handler goes on the driver, and the thread that segments, transcribes and
/// hands utterances to `intake` runs until the driver lets the handler go.
pub fn start(
    config: Config,
    channel: u64,
    intake: Inbox,
    driver: &mut songbird::Driver,
) -> Result<()> {
    let (heard, moments) = mpsc::channel();
    let receiver = Receiver {
        ears: Arc::new(Mutex::new(Ears::default())),
        heard,
    };
    for event in [
        songbird::CoreEvent::DriverConnect,
        songbird::CoreEvent::DriverReconnect,
        songbird::CoreEvent::SpeakingStateUpdate,
        songbird::CoreEvent::VoiceTick,
        songbird::CoreEvent::ClientDisconnect,
    ] {
        driver.add_global_event(songbird::Event::Core(event), receiver.clone());
    }
    let (pile, storage, unstored, voice_messages, activity, media_health) = (
        config.pile,
        config.storage,
        config.unstored,
        config.voice_messages,
        config.activity,
        config.media_health,
    );
    if voice_messages.is_some() {
        eprintln!(
            "[discord] hearing the voice messages of {} user(s)",
            config.voice_messages_from.len()
        );
    }
    std::thread::Builder::new()
        .name("discord-hearing".to_owned())
        .spawn(move || {
            let inbox = &intake;
            let load = move || -> Result<Box<dyn Transcribe>> {
                let ear = match &storage {
                    Some(storage) => voxtral::Voxtral::load_from_storage(storage)?,
                    None => voxtral::Voxtral::load(&pile)?,
                };
                // Hearing is ready: exclusive voice periods are applied only
                // from here on, so what is heard under one is published
                // under it ([`Work::Capturing`]).
                let _ = inbox.send(Work::Capturing);
                Ok(Box::new(ear))
            };
            hear_with_activity(
                moments,
                voice_messages,
                load,
                channel,
                &intake,
                &unstored,
                activity.as_deref(),
                media_health.as_deref(),
            );
        })
        .context("spawn the hearing thread")?;
    Ok(())
}

/// One speaker's share of a voice tick, or their leaving.
#[derive(Debug, PartialEq)]
pub enum Heard {
    /// 20 ms (or a packet's worth) of what they said, mono at [`RATE`].
    Audio { user: u64, samples: Vec<i16> },
    /// They are in the call and sent nothing this tick.
    Silence { user: u64 },
    /// They left the call.
    Left { user: u64 },
}

/// What one voice tick (or one departure) brought, and when.
#[derive(Debug)]
pub struct Moment {
    /// Wall time, in milliseconds since the Unix epoch.
    pub at_ms: u64,
    pub heard: Vec<Heard>,
}

/// What one SSRC sent in a tick, as the handler looks it up.
pub enum Sent<'a> {
    Audio(&'a [i16]),
    /// Known in the call, nothing decoded this tick.
    Silent,
    /// Not in this tick at all.
    Absent,
}

/// Which SSRCs are heard, and as whom: those Discord said belong to a user,
/// but never the bot's own. Everything else in a tick is never looked at.
#[derive(Debug, Default)]
pub struct Ears {
    /// The SSRC the bot sends with on its current connection.
    own: Option<u32>,
    speakers: HashMap<u32, u64>,
}

impl Ears {
    /// The driver connected (again) and sends with `ssrc`: that SSRC is the
    /// bot's own, and is not heard.
    pub fn connected(&mut self, ssrc: u32) {
        self.own = Some(ssrc);
        self.speakers.remove(&ssrc);
    }

    /// Discord says `ssrc` is `user` (a speaking state update). An SSRC of
    /// nobody named, or the bot's own, is forgotten, so that its audio is
    /// never taken for anybody's.
    pub fn speaking(&mut self, ssrc: u32, user: Option<u64>) {
        match user.filter(|_| self.own != Some(ssrc)) {
            Some(user) => {
                // A user has one SSRC at a time.
                self.speakers.retain(|_, heard| *heard != user);
                self.speakers.insert(ssrc, user);
            }
            None => {
                self.speakers.remove(&ssrc);
            }
        }
    }

    /// `user` left the call: their SSRC is forgotten. Whether they were
    /// heard, so that what they were saying is closed.
    pub fn left(&mut self, user: u64) -> bool {
        let before = self.speakers.len();
        self.speakers.retain(|_, heard| *heard != user);
        self.speakers.len() != before
    }

    /// One tick of the heard users, each looked up by SSRC through `sent`:
    /// only their SSRCs are ever asked about, and only their audio copied.
    pub fn tick<'a>(&self, sent: impl Fn(u32) -> Sent<'a>) -> Vec<Heard> {
        let mut heard = Vec::new();
        for (&ssrc, &user) in &self.speakers {
            match sent(ssrc) {
                Sent::Audio(samples) => heard.push(Heard::Audio {
                    user,
                    samples: samples.to_vec(),
                }),
                Sent::Silent => heard.push(Heard::Silence { user }),
                Sent::Absent => {}
            }
        }
        heard
    }
}

/// The handler on the driver: learns the bot's own SSRC as the driver
/// connects, maps the others as Discord names them, and copies each tick's
/// audio of the heard users into the hearing thread's channel without
/// waiting for it.
#[derive(Clone)]
struct Receiver {
    ears: Arc<Mutex<Ears>>,
    heard: mpsc::Sender<Moment>,
}

impl Receiver {
    fn ears(&self) -> std::sync::MutexGuard<'_, Ears> {
        self.ears
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn send(&self, heard: Vec<Heard>) {
        if !heard.is_empty() {
            // A hearing thread that is gone (its model did not load) hears
            // nothing more; the voice connection goes on.
            let _ = self.heard.send(Moment {
                at_ms: now_ms(),
                heard,
            });
        }
    }
}

#[async_trait::async_trait]
impl songbird::EventHandler for Receiver {
    async fn act(&self, context: &songbird::EventContext<'_>) -> Option<songbird::Event> {
        match context {
            songbird::EventContext::DriverConnect(connect)
            | songbird::EventContext::DriverReconnect(connect) => {
                self.ears().connected(connect.ssrc);
            }
            songbird::EventContext::SpeakingStateUpdate(speaking) => {
                self.ears()
                    .speaking(speaking.ssrc, speaking.user_id.map(|user| user.0));
            }
            songbird::EventContext::VoiceTick(tick) => {
                let heard = self.ears().tick(|ssrc| match tick.speaking.get(&ssrc) {
                    Some(data) => data
                        .decoded_voice
                        .as_deref()
                        .map_or(Sent::Silent, Sent::Audio),
                    None if tick.silent.contains(&ssrc) => Sent::Silent,
                    None => Sent::Absent,
                });
                self.send(heard);
            }
            songbird::EventContext::ClientDisconnect(gone) => {
                let user = gone.user_id.0;
                if self.ears().left(user) {
                    self.send(vec![Heard::Left { user }]);
                }
            }
            _ => {}
        }
        None
    }
}

/// A finished utterance of one user, mono at [`RATE`].
#[derive(Debug)]
pub struct Spoken {
    pub user: u64,
    /// When it began, in milliseconds since the Unix epoch.
    pub start_ms: u64,
    pub samples: Vec<f32>,
}

/// One heard user's stream: the segmenter running over it, and the wall time
/// of its first sample, from which its utterances are timed.
struct Stream {
    segmenter: Segmenter,
    origin_ms: u64,
    fed: u64,
    committed: usize,
}

impl Stream {
    fn new(origin_ms: u64) -> Self {
        Self {
            segmenter: Segmenter::new(
                RATE,
                VadConfig::default().with_end_silence_ms(END_SILENCE_MS),
            ),
            origin_ms,
            fed: 0,
            committed: 0,
        }
    }

    /// Where the stream's clock stands.
    fn now_ms(&self) -> u64 {
        self.origin_ms + self.fed * 1000 / RATE as u64
    }

    fn push(&mut self, user: u64, samples: &[f32], emit: &mut impl FnMut(Progress)) {
        let origin_ms = self.origin_ms;
        let mut completed = Vec::new();
        self.segmenter
            .push(samples, &mut |segment| completed.push(segment));
        for segment in completed {
            emit(Progress::Finished(spoken(user, origin_ms, segment)));
            self.committed = 0;
        }
        if let Some((start, captured)) = self.segmenter.captured() {
            if captured.len() > self.committed {
                emit(Progress::Samples {
                    user,
                    start_ms: origin_ms + (start as f64 / RATE as f64 * 1000.0).round() as u64,
                    offset: self.committed,
                    samples: captured[self.committed..].to_vec(),
                });
                self.committed = captured.len();
            }
        }
        self.fed += samples.len() as u64;
    }

    /// End what is being said if it has gone `silence_ms` without speech.
    fn end_sentence(
        &mut self,
        user: u64,
        silence_ms: usize,
        emit: &mut impl FnMut(Progress),
    ) -> bool {
        let origin_ms = self.origin_ms;
        let ended = self.segmenter.end_if_silent(silence_ms, &mut |segment| {
            emit(Progress::Finished(spoken(user, origin_ms, segment)))
        });
        if ended {
            self.committed = 0;
        }
        ended
    }

    /// The stream ends: what was being said is finished.
    fn close(mut self, user: u64, emit: &mut impl FnMut(Progress)) {
        let origin_ms = self.origin_ms;
        self.segmenter
            .flush(&mut |segment| emit(Progress::Finished(spoken(user, origin_ms, segment))));
    }
}

fn spoken(user: u64, origin_ms: u64, segment: Segment) -> Spoken {
    Spoken {
        user,
        start_ms: origin_ms + (segment.start_s * 1000.0).round() as u64,
        samples: segment.samples,
    }
}

/// Private handoff on the existing hearing thread; no partial intake output.
enum Progress {
    Samples {
        user: u64,
        start_ms: u64,
        offset: usize,
        samples: Vec<f32>,
    },
    Finished(Spoken),
}

/// The heard users' streams, cut into utterances by the energy segmenter
/// `hear` uses. Only what [`Ears`] let through ever reaches it.
#[derive(Default)]
pub struct Listener {
    streams: HashMap<u64, Stream>,
}

impl Listener {
    pub fn hear(&mut self, moment: Moment, emit: &mut impl FnMut(Spoken)) {
        self.hear_progress(moment, &mut |progress| {
            if let Progress::Finished(spoken) = progress {
                emit(spoken);
            }
        });
    }

    fn hear_progress(&mut self, moment: Moment, emit: &mut impl FnMut(Progress)) {
        for heard in moment.heard {
            match heard {
                Heard::Audio { user, samples } => {
                    let samples: Vec<f32> = samples
                        .iter()
                        .map(|&sample| f32::from(sample) / 32768.0)
                        .collect();
                    self.feed(user, moment.at_ms, &samples, emit);
                }
                Heard::Silence { user } => self.feed(user, moment.at_ms, &[0.0; TICK], emit),
                Heard::Left { user } => {
                    if let Some(stream) = self.streams.remove(&user) {
                        stream.close(user, emit);
                    }
                }
            }
        }
    }

    fn feed(&mut self, user: u64, at_ms: u64, samples: &[f32], emit: &mut impl FnMut(Progress)) {
        let stalled = self
            .streams
            .get(&user)
            .is_some_and(|stream| at_ms > stream.now_ms() + GAP_MS);
        if stalled {
            if let Some(stream) = self.streams.remove(&user) {
                stream.close(user, emit);
            }
        }
        self.streams
            .entry(user)
            .or_insert_with(|| Stream::new(at_ms))
            .push(user, samples, emit);
    }

    /// `user`'s words so far end a sentence: end their utterance if they
    /// have been silent `silence_ms`. Whether it ended.
    fn end_sentence(
        &mut self,
        user: u64,
        silence_ms: usize,
        emit: &mut impl FnMut(Progress),
    ) -> bool {
        self.streams
            .get_mut(&user)
            .is_some_and(|stream| stream.end_sentence(user, silence_ms, emit))
    }

    /// Hearing ends: everything being said is finished.
    pub fn flush(&mut self, emit: &mut impl FnMut(Spoken)) {
        self.flush_progress(&mut |progress| {
            if let Progress::Finished(spoken) = progress {
                emit(spoken);
            }
        });
    }

    fn flush_progress(&mut self, emit: &mut impl FnMut(Progress)) {
        for (user, stream) in self.streams.drain() {
            stream.close(user, emit);
        }
    }
}

/// What turns one utterance, mono samples at [`RATE`], into text. The model
/// and its backend sit behind it, so the backend can change without touching
/// what calls it.
pub trait Transcribe {
    fn listen(&self) -> Result<Box<dyn Transcription + '_>>;

    /// Audio, in milliseconds, a session must hear after a word before
    /// [`Transcription::heard`] can include it: how far its text runs
    /// behind its audio.
    fn settle_ms(&self) -> usize {
        0
    }

    fn transcribe(&self, samples: &[f32]) -> Result<String> {
        let mut session = self.listen()?;
        session.push(samples)?;
        session.finish()
    }

    /// Transcribe one utterance and return any open-set speaker attribution
    /// observed from the same encoder pass.
    fn transcribe_with_speaker(
        &self,
        samples: &[f32],
    ) -> Result<(String, Option<super::SpeakerAttribution>)> {
        let mut session = self.listen()?;
        session.push(samples)?;
        session.finish_with_speaker()
    }
}

/// One utterance, borrowed from a model owned outside all active sessions.
pub trait Transcription {
    fn push(&mut self, samples: &[f32]) -> Result<()>;
    fn finish(self: Box<Self>) -> Result<String>;

    /// The words heard so far, before [`Self::finish`]: never published,
    /// only read to tell whether they end a sentence. Empty when the
    /// backend cannot say.
    fn heard(&self) -> &str {
        ""
    }

    /// Current open-set speaker attribution over the frames heard so far, if
    /// speaker attribution is active on this session.
    fn speaker(&self) -> Option<super::SpeakerAttribution> {
        None
    }

    /// Finish the utterance and return its transcript together with its final
    /// open-set speaker attribution.
    fn finish_with_speaker(self: Box<Self>) -> Result<(String, Option<super::SpeakerAttribution>)> {
        let speaker = self.speaker();
        Ok((self.finish()?, speaker))
    }
}

struct Active<'a> {
    start_ms: u64,
    fed: usize,
    /// How much of the session's words has gone to intake as finished
    /// sentences, in bytes.
    published: usize,
    compute_seconds: f64,
    session: Result<Box<dyn Transcription + 'a>>,
}

impl<'a> Active<'a> {
    fn new(ear: &'a dyn Transcribe, start_ms: u64) -> Self {
        let started = Instant::now();
        let session = ear.listen();
        Self {
            start_ms,
            fed: 0,
            published: 0,
            compute_seconds: started.elapsed().as_secs_f64(),
            session,
        }
    }

    fn push(&mut self, samples: &[f32]) {
        let started = Instant::now();
        if let Ok(session) = &mut self.session {
            if let Err(error) = session.push(samples) {
                // Retain the failure until the full captured utterance closes.
                // No partial transcript is published and no audio is dropped.
                self.session = Err(error);
            }
        }
        self.fed += samples.len();
        self.compute_seconds += started.elapsed().as_secs_f64();
    }
}

fn advance<'a>(
    ear: &'a dyn Transcribe,
    active: &mut Option<(u64, Active<'a>)>,
    progress: Progress,
    channel: u64,
    intake: &Inbox,
    unstored: &Path,
) {
    match progress {
        Progress::Samples {
            user,
            start_ms,
            offset,
            samples,
        } => {
            // A deferred/preempted utterance may never restart mid-prefix.
            // Its authoritative complete PCM still lives in its Segmenter.
            if active.is_none() && offset == 0 {
                *active = Some((user, Active::new(ear, start_ms)));
            }
            if let Some((owner, current)) = active.as_mut() {
                if *owner == user {
                    if current.start_ms != start_ms || current.fed != offset {
                        current.session = Err(anyhow::anyhow!(
                            "hearing committed-prefix boundary mismatch"
                        ));
                    }
                    current.push(&samples);
                }
            }
        }
        Progress::Finished(spoken) => {
            if active
                .as_ref()
                .is_some_and(|(user, _)| *user == spoken.user)
            {
                let (_, mut current) = active.take().expect("matching owner");
                // The session heard the capture, of which the utterance is a
                // prefix: anything it heard past the utterance's end is the
                // trailing silence its close trimmed. A flush's last partial
                // frame may still be missing.
                let result = if current.start_ms != spoken.start_ms {
                    Err(anyhow::anyhow!(
                        "hearing committed-prefix boundary mismatch"
                    ))
                } else {
                    let fed = current.fed.min(spoken.samples.len());
                    current.push(&spoken.samples[fed..]);
                    let started = Instant::now();
                    let result = current
                        .session
                        .and_then(|session| session.finish_with_speaker());
                    current.compute_seconds += started.elapsed().as_secs_f64();
                    result
                };
                store_result(
                    result,
                    spoken,
                    None,
                    current.compute_seconds,
                    channel,
                    intake,
                    unstored,
                );
            } else {
                // Release unpublished recognition BEFORE the batch factory.
                // Drop only model state/text: the preempted user's full PCM is
                // retained and will batch at its unchanged completion boundary.
                // A failed slot holds only an error, not a Transcription: keep
                // it until its owner closes so fallback cannot hide the error.
                if active
                    .as_ref()
                    .is_some_and(|(_, current)| current.session.is_ok())
                {
                    *active = None;
                }
                let started = Instant::now();
                let result = ear.transcribe_with_speaker(&spoken.samples);
                store_result(
                    result,
                    spoken,
                    None,
                    started.elapsed().as_secs_f64(),
                    channel,
                    intake,
                    unstored,
                );
            }
        }
    }
}

/// What ends a sentence: `.`, `?` or `!`, or their full-width forms.
const SENTENCE_MARKS: [char; 6] = ['.', '?', '!', '\u{3002}', '\u{ff1f}', '\u{ff01}'];
/// Closing quotes and brackets a sentence's mark may sit inside.
const CLOSERS: [char; 6] = ['"', '\'', '\u{201d}', '\u{2019}', ')', ']'];

/// Whether `words` end like a finished sentence: with one of the
/// [`SENTENCE_MARKS`], perhaps inside [`CLOSERS`]. A trailing ellipsis is a
/// thought trailing off, not an end.
fn ends_sentence(words: &str) -> bool {
    let words = words.trim_end().trim_end_matches(CLOSERS);
    !words.ends_with("..") && words.ends_with(SENTENCE_MARKS)
}

/// Where each sentence in `words` that more words follow ends, in bytes:
/// after its mark and any [`CLOSERS`], where whitespace and then a word
/// come next (a full-width mark needs no whitespace). The words have gone on
/// past such a sentence, so it is finished. An ellipsis ends none, nor does
/// a mark inside a word (`3.5`); an abbreviation (`Mr. Smith`) does.
fn passed_sentence_ends(words: &str) -> Vec<usize> {
    let mut ends = Vec::new();
    let mut chars = words.char_indices().peekable();
    let mut previous = None;
    while let Some((at, mark)) = chars.next() {
        let ellipsis =
            mark == '.' && (previous == Some('.') || chars.peek().is_some_and(|&(_, c)| c == '.'));
        previous = Some(mark);
        if !SENTENCE_MARKS.contains(&mark) || ellipsis {
            continue;
        }
        let after = &words[at + mark.len_utf8()..];
        let after = after.trim_start_matches(CLOSERS);
        let end = words.len() - after.len();
        let next = after.trim_start();
        let spaced = next.len() < after.len() || !mark.is_ascii();
        if spaced
            && next
                .chars()
                .next()
                .is_some_and(|c| !SENTENCE_MARKS.contains(&c) && !CLOSERS.contains(&c))
        {
            ends.push(end);
        }
    }
    ends
}

/// Every sentence the online session's words have gone on past that has not
/// gone to intake yet, to intake: text only, news before the utterance
/// closes ([`Work::Sentence`]). The utterance keeps them all.
fn publish_sentences(active: &mut Option<(u64, Active<'_>)>, channel: u64, intake: &Inbox) {
    let Some((user, current)) = active.as_mut() else {
        return;
    };
    let Ok(session) = &current.session else {
        return;
    };
    let words = session.heard();
    for end in passed_sentence_ends(words) {
        if end <= current.published {
            continue;
        }
        let text = words[current.published..end].trim();
        current.published = end;
        if text.is_empty() {
            continue;
        }
        let sentence = Sentence {
            channel,
            user: *user,
            start_ms: current.start_ms,
            heard_ms: current.start_ms + (current.fed * 1000 / RATE) as u64,
            text: text.to_owned(),
            speaker: session.speaker(),
        };
        let characters = sentence.text.chars().count();
        if intake.send(Work::Sentence(sentence)).is_err() {
            eprintln!(
                "[discord] intake has stopped; a sentence of user {user} is not published \
                 (its utterance keeps it)"
            );
        } else {
            eprintln!(
                "[discord] user {user} finished a sentence while speaking ({characters} \
                 characters)"
            );
        }
    }
}

/// One moment through the listener and the transcriber, then the sentences
/// the words have gone on past to intake ([`publish_sentences`]), then the
/// early end:
/// when the words the online session has heard end a sentence and its
/// speaker has been silent [`SENTENCE_SILENCE_MS`] (and the transcriber's
/// [`Transcribe::settle_ms`]), the utterance closes now instead of after
/// [`END_SILENCE_MS`]. Only the online owner has words to judge; a deferred
/// speaker waits for the full silence.
fn hear_moment<'a>(
    ear: &'a dyn Transcribe,
    active: &mut Option<(u64, Active<'a>)>,
    listener: &mut Listener,
    moment: Moment,
    channel: u64,
    intake: &Inbox,
    unstored: &Path,
) {
    listener.hear_progress(moment, &mut |progress| {
        advance(ear, active, progress, channel, intake, unstored)
    });
    publish_sentences(active, channel, intake);
    let Some(user) = active.as_ref().and_then(|(user, current)| {
        let words = current.session.as_ref().ok()?.heard();
        ends_sentence(words).then_some(*user)
    }) else {
        return;
    };
    let silence_ms = SENTENCE_SILENCE_MS.max(ear.settle_ms());
    let ended = listener.end_sentence(user, silence_ms, &mut |progress| {
        advance(ear, active, progress, channel, intake, unstored)
    });
    if ended {
        eprintln!(
            "[discord] user {user} ended a sentence; closed after {silence_ms} ms of silence"
        );
    }
}

/// The hearing thread: loads the transcriber, then cuts what comes in into
/// utterances and stores each, until the handler lets go of the channel.
/// Voice messages are transcribed a piece per pass, after every moment that
/// has come is heard and while no utterance is being recognized; one still
/// waiting or part way through when the handler lets go is not heard.
#[cfg_attr(not(test), allow(dead_code))]
fn hear(
    moments: mpsc::Receiver<Moment>,
    voice_messages: Option<mpsc::Receiver<VoiceMessage>>,
    load: impl FnOnce() -> Result<Box<dyn Transcribe>>,
    channel: u64,
    intake: &Inbox,
    unstored: &Path,
) {
    hear_with_activity(
        moments,
        voice_messages,
        load,
        channel,
        intake,
        unstored,
        None,
        None,
    );
}

fn panic_payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "panic".to_owned()
    }
}

fn hear_with_activity(
    moments: mpsc::Receiver<Moment>,
    voice_messages: Option<mpsc::Receiver<VoiceMessage>>,
    load: impl FnOnce() -> Result<Box<dyn Transcribe>>,
    channel: u64,
    intake: &Inbox,
    unstored: &Path,
    activity: Option<&super::live::VoiceActivity>,
    media_health: Option<&super::live::MediaHealth>,
) {
    if let Some(health) = media_health {
        health.set_hearing(super::live::MediaWorkerState::Loading);
    }
    let started = Instant::now();
    let ear = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(load)) {
        Ok(Ok(ear)) => ear,
        Ok(Err(error)) => {
            let message = format!("the transcriber did not load: {error:#}");
            eprintln!("[discord] hearing is off: {message}");
            if let Some(health) = media_health {
                health.set_hearing(super::live::MediaWorkerState::Failed { error: message });
            }
            return;
        }
        Err(payload) => {
            let message = format!(
                "the transcriber panicked during load: {}",
                panic_payload_text(&*payload)
            );
            eprintln!("[discord] hearing is off: {message}");
            if let Some(health) = media_health {
                health.set_hearing(super::live::MediaWorkerState::Failed { error: message });
            }
            return;
        }
    };
    let elapsed = started.elapsed().as_secs_f64();
    let detail = format!("transcriber loaded in {elapsed:.1} s");
    eprintln!("[discord] hearing ready ({detail})");
    if let Some(health) = media_health {
        health.set_hearing(super::live::MediaWorkerState::Ready {
            detail: Some(detail),
        });
    }
    let run_loop = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        hear_loop(
            moments,
            voice_messages,
            ear,
            channel,
            intake,
            unstored,
            activity,
        );
    }));
    if let Err(payload) = run_loop {
        let message = format!(
            "the hearing worker panicked: {}",
            panic_payload_text(&*payload)
        );
        eprintln!("[discord] hearing stopped fatally: {message}");
        if let Some(health) = media_health {
            health.set_hearing(super::live::MediaWorkerState::Failed { error: message });
        }
    }
}

fn hear_loop(
    moments: mpsc::Receiver<Moment>,
    voice_messages: Option<mpsc::Receiver<VoiceMessage>>,
    ear: Box<dyn Transcribe>,
    channel: u64,
    intake: &Inbox,
    unstored: &Path,
    activity: Option<&super::live::VoiceActivity>,
) {
    // One loaded owner and at most one borrowed recognition session. All GPU
    // work stays on this thread; deferred users keep their exact captured PCM.
    let mut active = None;
    let mut listener = Listener::default();
    // The voice message being heard, a piece per pass.
    let mut pending: Option<Pieces> = None;
    loop {
        // With a piece waiting and nobody being recognized, no tick is
        // waited for; otherwise a tick, or the poll for a voice message.
        let wait = if pending.is_some() && active.is_none() {
            std::time::Duration::ZERO
        } else {
            VOICE_MESSAGE_POLL
        };
        let mut next = moments.recv_timeout(wait);
        // Every tick that has come is heard before another piece is.
        let disconnected = loop {
            match next {
                Ok(moment) => {
                    let has_audio = moment
                        .heard
                        .iter()
                        .any(|item| matches!(item, Heard::Audio { .. }));
                    let _busy = if has_audio || active.is_some() {
                        activity.map(super::live::VoiceActivity::begin_gpu_work)
                    } else {
                        None
                    };
                    hear_moment(
                        &*ear,
                        &mut active,
                        &mut listener,
                        moment,
                        channel,
                        intake,
                        unstored,
                    );
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break false,
                Err(mpsc::RecvTimeoutError::Disconnected) => break true,
            }
            next = moments.recv_timeout(std::time::Duration::ZERO);
        };
        if disconnected {
            break;
        }
        if active.is_some() {
            continue;
        }
        if pending.is_none() {
            pending = voice_messages
                .as_ref()
                .and_then(|queue| queue.try_recv().ok())
                .map(Pieces::new);
        }
        if let Some(pieces) = pending.as_mut() {
            let _busy = activity.map(super::live::VoiceActivity::begin_gpu_work);
            if pieces.hear_next(&*ear) {
                if let Some(pieces) = pending.take() {
                    pieces.store(intake, unstored);
                }
            }
        }
    }
    if let Some(pieces) = pending {
        eprintln!(
            "[discord] hearing stopped part way through a voice message of user {} in \
             channel {}; it is not heard",
            pieces.message.user, pieces.message.channel
        );
    }
    listener.flush_progress(&mut |progress| {
        advance(&*ear, &mut active, progress, channel, intake, unstored)
    });
    debug_assert!(active.is_none());
}

/// A voice message being heard: cut where its speaker pauses ([`cut`]),
/// and transcribed a piece at a time, so that what is said in the call
/// meanwhile is heard between its pieces.
struct Pieces {
    message: VoiceMessage,
    pieces: std::collections::VecDeque<Spoken>,
    /// The words of the pieces heard so far, or why one could not be.
    words: Result<Vec<String>>,
    /// Any speaker attributions produced across pieces of this voice message.
    speakers: Vec<super::SpeakerAttribution>,
    took: f64,
}

impl Pieces {
    fn new(message: VoiceMessage) -> Self {
        let pieces = cut(&message.samples).into();
        Self {
            message,
            pieces,
            words: Ok(Vec::new()),
            speakers: Vec::new(),
            took: 0.0,
        }
    }

    /// Transcribe the next piece; true once there is none left to.
    fn hear_next(&mut self, ear: &dyn Transcribe) -> bool {
        let Ok(words) = &mut self.words else {
            return true;
        };
        let Some(piece) = self.pieces.pop_front() else {
            return true;
        };
        let started = Instant::now();
        match ear.transcribe_with_speaker(&piece.samples) {
            Ok((heard, speaker)) => {
                words.push(heard.trim().to_owned());
                if let Some(speaker) = speaker {
                    self.speakers.push(speaker);
                }
            }
            Err(error) => self.words = Err(error),
        }
        self.took += started.elapsed().as_secs_f64();
        self.pieces.is_empty() || self.words.is_err()
    }

    /// Hand the words of every piece to intake as one utterance of the
    /// message's author in its channel, as [`store_result`] stores what is
    /// said in the voice channel, with the stored recording for its audio.
    fn store(self, intake: &Inbox, unstored: &Path) {
        let message = self.message;
        eprintln!(
            "[discord] voice message of user {} in channel {}: {:.1} s of audio",
            message.user,
            message.channel,
            message.samples.len() as f64 / RATE as f64
        );
        let combined_speaker = combine_piece_attributions(&self.speakers);
        let transcribed = self.words.map(|words| {
            let text = words
                .iter()
                .filter(|words| !words.is_empty())
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            (text, combined_speaker)
        });
        let spoken = Spoken {
            user: message.user,
            start_ms: message.start_ms,
            samples: message.samples,
        };
        store_result(
            transcribed,
            spoken,
            Some(message.attachment),
            self.took,
            message.channel,
            intake,
            unstored,
        );
    }
}

/// Combine per-piece speaker attributions across a multi-piece voice message:
/// fails closed to `Unknown(Conflicting)` if pieces identify different people.
fn combine_piece_attributions(
    speakers: &[super::SpeakerAttribution],
) -> Option<super::SpeakerAttribution> {
    use super::{SpeakerAttribution, UnknownSpeakerReason};
    if speakers.is_empty() {
        return None;
    }
    if speakers.len() == 1 {
        return Some(speakers[0].clone());
    }
    let mut identified: Option<(triblespace::prelude::Id, &SpeakerAttribution, f64)> = None;
    for speaker in speakers {
        if let SpeakerAttribution::Identified { person, score, .. } = speaker {
            match identified {
                None => identified = Some((*person, speaker, *score)),
                Some((existing, _, best_score)) if existing == *person => {
                    if *score > best_score {
                        identified = Some((*person, speaker, *score));
                    }
                }
                Some(_) => {
                    return Some(SpeakerAttribution::Unknown {
                        reason: UnknownSpeakerReason::Conflicting,
                        best_score: None,
                        margin: None,
                    });
                }
            }
        }
    }
    if let Some((_, best, _)) = identified {
        return Some(best.clone());
    }
    speakers
        .iter()
        .max_by(|a, b| {
            let sa = match a {
                SpeakerAttribution::Unknown { best_score, .. } => {
                    best_score.unwrap_or(f64::NEG_INFINITY)
                }
                _ => f64::NEG_INFINITY,
            };
            let sb = match b {
                SpeakerAttribution::Unknown { best_score, .. } => {
                    best_score.unwrap_or(f64::NEG_INFINITY)
                }
                _ => f64::NEG_INFINITY,
            };
            sa.total_cmp(&sb)
        })
        .cloned()
}

/// Transcribe one utterance and hand it to intake; keep it in `unstored`
/// when intake is gone, and keep its audio there when it cannot be
/// transcribed. One with no words in it is not stored.
#[cfg(test)]
fn store(ear: &mut dyn Transcribe, spoken: Spoken, channel: u64, intake: &Inbox, unstored: &Path) {
    let started = Instant::now();
    let transcribed = ear.transcribe_with_speaker(&spoken.samples);
    let took = started.elapsed().as_secs_f64();
    store_result(transcribed, spoken, None, took, channel, intake, unstored);
}

/// Hand what was heard to intake. `attachment` is the stored recording it
/// was heard from (a voice message's), which stands for its audio: then no
/// WAV is made of it.
fn store_result(
    transcribed: Result<(String, Option<super::SpeakerAttribution>)>,
    spoken: Spoken,
    attachment: Option<triblespace::prelude::Id>,
    took: f64,
    channel: u64,
    intake: &Inbox,
    unstored: &Path,
) {
    let seconds = spoken.samples.len() as f64 / RATE as f64;
    let mut utterance = Utterance {
        channel,
        user: spoken.user,
        start_ms: spoken.start_ms,
        transcript: String::new(),
        wav: match attachment {
            Some(_) => Vec::new(),
            None => wav_pcm16(&spoken.samples),
        },
        attachment,
        speaker: None,
    };
    match transcribed {
        Ok((transcript, _)) if transcript.trim().is_empty() => {
            eprintln!(
                "[discord] heard {seconds:.1} s from user {} with no words in it ({took:.1} s); \
                 not stored",
                spoken.user
            );
            return;
        }
        Ok((transcript, speaker)) => {
            utterance.transcript = transcript.trim().to_owned();
            utterance.speaker = speaker;
        }
        Err(error) => {
            eprintln!(
                "[discord] transcribing {seconds:.1} s from user {} failed: {error:#}; its \
                 audio is kept in {}",
                spoken.user,
                unstored.display()
            );
            intake::keep_utterance(unstored, &utterance);
            return;
        }
    }
    eprintln!(
        "[discord] heard {seconds:.1} s from user {}, transcribed in {took:.1} s ({} \
         characters)",
        spoken.user,
        utterance.transcript.chars().count()
    );
    if let Err(Work::Utterance(utterance)) = intake.send(Work::Utterance(utterance)) {
        eprintln!(
            "[discord] intake has stopped; the utterance is kept in {}",
            unstored.display()
        );
        intake::keep_utterance(unstored, &utterance);
    }
}

/// `discord hear`: a recorded clip, mono at [`RATE`], heard the way the
/// voice channel is but without Discord or a pile: one speaker's 20 ms ticks
/// through the same [`Listener`] and transcriber. Each utterance is written
/// to `out` with where it began in the clip, how long it is, how long it took
/// to transcribe, and its words, since the clip is the caller's own. Nothing
/// is stored. A voice message is heard this way ([`Pieces`]).
pub fn hear_clip(pile: &Path, clip: &[f32], out: &mut crate::out::Out<'_>) -> Result<()> {
    let started = Instant::now();
    let ear = voxtral::Voxtral::load(pile)?;
    out.line(format!(
        "transcriber loaded in {:.1} s",
        started.elapsed().as_secs_f64()
    ))?;
    for spoken in cut(clip) {
        let started = Instant::now();
        let (text, speaker) = ear.transcribe_with_speaker(&spoken.samples)?;
        let badge = speaker
            .as_ref()
            .map(|speaker| format!(" {}", speaker.format_badge()))
            .unwrap_or_default();
        out.line(format!(
            "at {:.2} s, {:.2} s of audio transcribed in {:.1} s{badge}: {}",
            spoken.start_ms as f64 / 1000.0,
            spoken.samples.len() as f64 / RATE as f64,
            started.elapsed().as_secs_f64(),
            text.trim()
        ))?;
    }
    Ok(())
}

/// A recording of one speaker, mono at [`RATE`], cut into utterances the way
/// the voice channel is: its 20 ms ticks through a [`Listener`] of its own.
/// Each utterance's `start_ms` is where it begins in the recording.
fn cut(clip: &[f32]) -> Vec<Spoken> {
    let mut listener = Listener::default();
    let mut spoken = Vec::new();
    for (tick, samples) in (0..).zip(clip.chunks(TICK)) {
        let samples = samples.iter().map(|&s| (s * 32768.0) as i16).collect();
        let moment = Moment {
            at_ms: 20 * tick,
            heard: vec![Heard::Audio { user: 0, samples }],
        };
        listener.hear(moment, &mut |s| spoken.push(s));
    }
    listener.flush(&mut |s| spoken.push(s));
    spoken
}

/// `discord warm --hear`: the transcriber loaded the way `live --hear` loads
/// it, then `clip` (mono at `rate`) transcribed once as one utterance, with
/// no Discord. Loading compiles the stream's kernels and the utterance
/// compiles the rest, so a start in the same directory finds them cached.
/// Both are timed and written to `out`, the words with them. Nothing is
/// stored.
pub fn warm(pile: &Path, clip: &[f32], rate: u32, out: &mut crate::out::Out<'_>) -> Result<()> {
    let started = Instant::now();
    let ear = voxtral::Voxtral::load(pile)?;
    out.line(format!(
        "hearing loaded in {:.1} s",
        started.elapsed().as_secs_f64()
    ))?;
    let clip = at_rate(clip, rate);
    let started = Instant::now();
    let text = ear.transcribe(&clip)?;
    out.line(format!(
        "transcribed {:.1} s of audio in {:.1} s: \"{}\"",
        clip.len() as f64 / RATE as f64,
        started.elapsed().as_secs_f64(),
        text.trim()
    ))
}

/// `clip`, mono at `rate`, brought to [`RATE`] by rodio's resampler, the one
/// the speaker sink runs the voice through. Identity at [`RATE`].
fn at_rate(clip: &[f32], rate: u32) -> Vec<f32> {
    use std::num::NonZero;
    if rate as usize == RATE {
        return clip.to_vec();
    }
    let mono = NonZero::new(1).expect("one channel");
    let rate = NonZero::new(rate).expect("a rate");
    let heard = NonZero::new(RATE as u32).expect("the hearing rate");
    let clip = rodio::buffer::SamplesBuffer::new(mono, rate, clip);
    rodio::source::UniformSourceIterator::new(clip, mono, heard).collect()
}

/// A 16-bit mono PCM WAV of `samples` at [`RATE`]. They came from 16-bit PCM
/// divided by 32768, so they go back exactly.
pub fn wav_pcm16(samples: &[f32]) -> Vec<u8> {
    let data = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + samples.len() * 2);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&(RATE as u32).to_le_bytes());
    wav.extend_from_slice(&(RATE as u32 * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data.to_le_bytes());
    for sample in samples {
        let pcm = (sample * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
        wav.extend_from_slice(&pcm.to_le_bytes());
    }
    wav
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// mary's Voxtral-Mini-4B-Realtime, streaming on CUDA (`mary::hear`, with
/// mary's `voxtral-cuda`), behind [`Transcribe`].
mod voxtral {
    use super::{Transcribe, Transcription};
    use crate::discord::SpeakerAttribution;
    use crate::voice::LoadedSpeakerBank;
    use anyhow::{Context, Result};
    use std::path::Path;
    use std::sync::Arc;

    /// How far the text lags the audio, mary's default for the stream.
    const DELAY_MS: usize = 480;
    /// Audio after a word before the stream has written it: the delay, plus
    /// up to one 80 ms audio token for the word's end to fall anywhere in
    /// its token and the 2.5 ms window lookahead, rounded up to 20 ms ticks
    /// with one tick to spare (mary's `StreamingTranscriber::push` encodes
    /// token `k` once it has `1280 k + 1320` samples).
    const SETTLE_MS: usize = DELAY_MS + 120;
    /// Samples per 80 ms Voxtral encoder frame at 16 kHz.
    const SAMPLES_PER_FRAME: usize = 1_280;

    pub(super) fn load_optional_speaker_bank(
        storage: &crate::storage::Storage,
        last_logged_count: &std::sync::Mutex<Option<usize>>,
    ) -> Option<Arc<LoadedSpeakerBank>> {
        let mut last = last_logged_count.lock().unwrap_or_else(|e| e.into_inner());
        match crate::voice::Voice::with_storage(storage.clone()).load_speaker_bank() {
            Ok(noted) => {
                let count = noted.value.len();
                let changed = *last != Some(count);
                if changed {
                    for note in &noted.notes {
                        eprintln!("[discord] speaker bank note: {note}");
                    }
                    if count == 0 {
                        if last.is_some() {
                            eprintln!("[discord] speaker bank cleared (0 enrolled speakers)");
                        }
                    } else {
                        eprintln!("[discord] speaker bank ready ({count} enrolled speaker(s))");
                    }
                    *last = Some(count);
                }
                (count > 0).then(|| Arc::new(noted.value))
            }
            Err(error) => {
                if *last != Some(0) {
                    eprintln!(
                        "[discord] speaker attribution off (could not load Voice speaker bank): \
                         {error:#}"
                    );
                    *last = Some(0);
                }
                None
            }
        }
    }

    /// Build an active-speech frame mask from per-80ms-frame RMS values,
    /// matching `mary::models::voxtral::voiceprint::active_frame_mask`.
    fn active_mask_from_rms(rms: &[f32], n_frames: usize) -> Vec<bool> {
        if n_frames == 0 {
            return Vec::new();
        }
        if rms.is_empty() {
            return vec![true; n_frames];
        }
        let mean_sq = rms
            .iter()
            .take(n_frames)
            .map(|&r| f64::from(r) * f64::from(r))
            .sum::<f64>()
            / n_frames as f64;
        let clip_rms = (mean_sq.sqrt() as f32).max(1e-8);
        let cutoff = mary::models::voxtral::voiceprint::DEFAULT_ACTIVE_REL_RMS * clip_rms;
        let mut mask: Vec<bool> = (0..n_frames)
            .map(|idx| rms.get(idx).copied().unwrap_or(0.0) >= cutoff)
            .collect();
        if !mask.iter().any(|&a| a) {
            mask.fill(true);
        }
        mask
    }

    pub struct Voxtral {
        ears: mary::hear::Ears,
        storage: crate::storage::Storage,
        last_bank_count: std::sync::Mutex<Option<usize>>,
    }

    impl Voxtral {
        /// Load the weights and the tokenizer from the pile's model
        /// collection, and compile the stream's kernels before the first
        /// utterance.
        pub fn load(pile: &Path) -> Result<Self> {
            let models = crate::model_storage::models(pile)?;
            // Every tensor is copied to the device; nothing stays aliased.
            let ears = mary::hear::Ears::load(&models, Default::default())
                .with_context(|| format!("load Voxtral from the models of {}", pile.display()))?;
            let storage = crate::storage::Storage::new(pile.to_path_buf(), None);
            let last_bank_count = std::sync::Mutex::new(None);
            let _ = load_optional_speaker_bank(&storage, &last_bank_count);
            Ok(Self {
                ears,
                storage,
                last_bank_count,
            })
        }

        pub fn load_from_storage(storage: &crate::storage::Storage) -> Result<Self> {
            let models = crate::model_storage::models_from_storage(storage)?;
            // Every tensor is copied to the device; nothing stays aliased.
            let ears = mary::hear::Ears::load(&models, Default::default()).with_context(|| {
                format!(
                    "load Voxtral from the models of {}",
                    storage.path().display()
                )
            })?;
            let last_bank_count = std::sync::Mutex::new(None);
            let _ = load_optional_speaker_bank(storage, &last_bank_count);
            Ok(Self {
                ears,
                storage: storage.clone(),
                last_bank_count,
            })
        }

        /// Query the current enrolled `SpeakerBank` directly from `Storage`
        /// (stored-only Rank9 + residual), so live voiceprint enrollments and
        /// retirements take effect immediately without restarting the daemon.
        pub fn current_speaker_bank(&self) -> Option<Arc<LoadedSpeakerBank>> {
            load_optional_speaker_bank(&self.storage, &self.last_bank_count)
        }

        /// Borrow the loaded resident [`mary::hear::Ears`] for encoder-only
        /// `Vox_L16` voiceprint enrollment without a second GPU weight copy.
        pub fn ears(&self) -> &mary::hear::Ears {
            &self.ears
        }
    }

    struct Session<'a> {
        ears: &'a mary::hear::Ears,
        listening: Option<mary::hear::Listening<'a>>,
        speaker_bank: Option<Arc<LoadedSpeakerBank>>,
        prosody_frames: Vec<f32>,
        prosody_count: usize,
        prosody_dim: usize,
        frame_rms: Vec<f32>,
        rms_accum_sq: f64,
        rms_accum_n: usize,
        text: String,
    }

    impl<'a> Session<'a> {
        fn start_listening(&self) -> mary::hear::Listening<'a> {
            if self.speaker_bank.is_some() {
                self.ears.listen_with_prosody(DELAY_MS)
            } else {
                self.ears.listen(DELAY_MS)
            }
        }

        fn track_samples(&mut self, samples: &[f32]) {
            if self.speaker_bank.is_none() {
                return;
            }
            for &sample in samples {
                let s = f64::from(sample);
                self.rms_accum_sq += s * s;
                self.rms_accum_n += 1;
                if self.rms_accum_n == SAMPLES_PER_FRAME {
                    self.frame_rms
                        .push((self.rms_accum_sq / SAMPLES_PER_FRAME as f64).sqrt() as f32);
                    self.rms_accum_sq = 0.0;
                    self.rms_accum_n = 0;
                }
            }
        }

        fn flush_partial_rms(&mut self) {
            if self.rms_accum_n > 0 {
                self.frame_rms
                    .push((self.rms_accum_sq / self.rms_accum_n as f64).sqrt() as f32);
                self.rms_accum_sq = 0.0;
                self.rms_accum_n = 0;
            }
        }

        fn append_prosody(&mut self, pf: mary::hear::ProsodyFrames) {
            if pf.count == 0 || pf.dim == 0 {
                return;
            }
            if self.prosody_dim == 0 {
                self.prosody_dim = pf.dim;
            }
            if pf.dim == self.prosody_dim {
                self.prosody_frames.extend_from_slice(&pf.frames);
                self.prosody_count += pf.count;
            }
        }

        fn finish_listening(&mut self, listening: mary::hear::Listening<'a>) {
            if self.speaker_bank.is_some() {
                let (tail, pf) = listening.finish_with_prosody();
                self.text += &tail;
                self.flush_partial_rms();
                self.append_prosody(pf);
            } else {
                self.text += &listening.finish();
            }
        }

        fn attribute_accumulated(&self) -> Option<SpeakerAttribution> {
            let bank = self.speaker_bank.as_deref()?;
            if self.prosody_count == 0 || self.prosody_dim == 0 {
                return None;
            }
            let pf = mary::hear::ProsodyFrames {
                frames: self.prosody_frames.clone(),
                count: self.prosody_count,
                dim: self.prosody_dim,
            };
            let active = active_mask_from_rms(&self.frame_rms, self.prosody_count);
            match bank.attribute_frames(
                &pf,
                Some(&active),
                mary::models::voxtral::voiceprint::AttributionConfig::default(),
            ) {
                Ok(attribution) => Some(attribution),
                Err(error) => {
                    eprintln!("[discord] speaker attribution failed: {error:#}");
                    None
                }
            }
        }
    }

    impl Transcribe for Voxtral {
        fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
            let speaker_bank = self.current_speaker_bank();
            let listening = if speaker_bank.is_some() {
                self.ears.listen_with_prosody(DELAY_MS)
            } else {
                self.ears.listen(DELAY_MS)
            };
            Ok(Box::new(Session {
                ears: &self.ears,
                listening: Some(listening),
                speaker_bank,
                prosody_frames: Vec::new(),
                prosody_count: 0,
                prosody_dim: 0,
                frame_rms: Vec::new(),
                rms_accum_sq: 0.0,
                rms_accum_n: 0,
                text: String::new(),
            }))
        }

        fn settle_ms(&self) -> usize {
            SETTLE_MS
        }
    }

    impl Transcription for Session<'_> {
        fn push(&mut self, mut samples: &[f32]) -> Result<()> {
            while !samples.is_empty() {
                let listening = self.listening.as_mut().expect("active stream");
                anyhow::ensure!(
                    !listening.is_finished(),
                    "Voxtral ended before the utterance's remaining audio"
                );
                if listening.is_full() {
                    let full = self.listening.take().unwrap();
                    self.finish_listening(full);
                    self.listening = Some(self.start_listening());
                    continue;
                }
                let room = listening.room();
                let (now, later) = samples.split_at(samples.len().min(room));
                self.text += &listening.push(now);
                let drained = if self.speaker_bank.is_some() {
                    Some(listening.drain_prosody_with_rms().0)
                } else {
                    None
                };
                self.track_samples(now);
                if let Some(pf) = drained {
                    self.append_prosody(pf);
                }
                samples = later;
            }
            Ok(())
        }

        fn finish(mut self: Box<Self>) -> Result<String> {
            let listening = self.listening.take().expect("finish once");
            self.finish_listening(listening);
            Ok(self.text)
        }

        fn heard(&self) -> &str {
            &self.text
        }

        fn speaker(&self) -> Option<SpeakerAttribution> {
            self.attribute_accumulated()
        }

        fn finish_with_speaker(
            mut self: Box<Self>,
        ) -> Result<(String, Option<SpeakerAttribution>)> {
            let listening = self.listening.take().expect("finish once");
            self.finish_listening(listening);
            let speaker = self.attribute_accumulated();
            Ok((self.text, speaker))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// A 24 kHz clip comes out at the hearing rate and the same length in
    /// seconds; one already at the rate is untouched.
    #[test]
    fn warm_brings_the_clip_to_the_hearing_rate() {
        let clip: Vec<f32> = (0..24_000 * 3)
            .map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / 24_000.0).sin() * 0.5)
            .collect();
        let heard = at_rate(&clip, 24_000);
        let expected = RATE * 3;
        assert!(
            heard.len().abs_diff(expected) <= RATE / 100,
            "{} samples for {expected}",
            heard.len()
        );
        assert!(heard.iter().all(|s| s.abs() <= 0.5 + 1e-3));
        assert_eq!(at_rate(&clip[..RATE], RATE as u32), clip[..RATE]);
    }

    const JP: u64 = 100000000000000400;
    const OTHER: u64 = 100000000000000500;
    const BOT: u64 = 100000000000000600;

    // Uses only existing 1ead APIs, allowing a test-only baseline transplant:
    // Listener -> advance -> fake Transcribe decides the actual boundary.
    #[test]
    fn ordinary_pause_stays_one_final_utterance_with_exact_pcm() {
        let ear = Meter::default();
        let mut active = None;
        let mut listener = Listener::default();
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let script = [
            (false, 600),
            (true, 800),
            (false, 400),
            (true, 800),
            (false, 1200),
        ];
        let moments = ticks(JP, 0, &script);
        let all_pcm: Vec<f32> = moments
            .iter()
            .flat_map(|m| match &m.heard[0] {
                Heard::Audio { samples, .. } => samples
                    .iter()
                    .map(|&s| f32::from(s) / 32768.0)
                    .collect::<Vec<_>>(),
                Heard::Silence { .. } => vec![0.0; TICK],
                Heard::Left { .. } => unreachable!(),
            })
            .collect();
        let mut captured = Vec::new();
        let mut published = Vec::new();
        let mut pushed_before_pause = false;
        let mut published_early = false;
        for moment in moments {
            let end_ms = moment.at_ms + 20;
            listener.hear_progress(moment, &mut |progress| {
                if let Progress::Finished(ref spoken) = progress {
                    captured.push((spoken.user, spoken.start_ms, spoken.samples.clone()));
                }
                advance(&ear, &mut active, progress, 7, &intake, directory.path());
            });
            if end_ms == 1400 {
                pushed_before_pause = ear.attempts.borrow().iter().any(|p| !p.is_empty());
            }
            while let Ok(work) = queue.try_recv() {
                let Work::Utterance(item) = work else {
                    panic!("unexpected intake work")
                };
                published_early |= end_ms < 3400;
                published.push(item);
            }
        }
        // Expected behavioral RED on 1ead: two publications, not one. This
        // assertion precedes the no-early-publication checks.
        assert_eq!(
            published.len(),
            1,
            "a 400 ms pause, under the 800 ms close, must not split the turn"
        );
        assert_eq!(captured.len(), 1);
        assert!(
            pushed_before_pause,
            "recognition must stay online during speech"
        );
        assert!(!published_early, "no partial news before the 800 ms close");
        assert!(active.is_none());
        assert_eq!(ear.peak.get(), 1);
        assert_eq!(ear.live.get(), 0);
        assert_eq!(*ear.finished.borrow(), [0]);
        // Three onset frames complete at660ms; the unchanged240ms preroll
        // begins at420ms. Second burst ends 2600 ms; keep exactly200ms tail.
        let expected = &all_pcm[RATE * 420 / 1000..RATE * 2800 / 1000];
        let (user, start, pcm) = &captured[0];
        assert_eq!((*user, *start), (JP, 420));
        assert_eq!(pcm, expected);
        // The session heard the utterance and then the silence its close
        // trimmed (it hears trailing silence as it happens, so that a
        // streaming recognizer can finish writing the last word).
        assert_eq!(ear.attempts.borrow().len(), 1);
        heard_utterance_then_trimmed_silence(&ear.attempts.borrow()[0], expected);
        let pause = (RATE * (1400 - 420) / 1000)..(RATE * (1800 - 420) / 1000);
        assert!(pcm[pause].iter().all(|&s| s == 0.0));
        assert!(pcm[pcm.len() - RATE / 5..].iter().all(|&s| s == 0.0));
        assert!(
            pcm[pcm.len() - RATE / 5 - TICK..pcm.len() - RATE / 5]
                .iter()
                .any(|&s| s != 0.0),
            "tail must follow actual speech"
        );
        assert_eq!((published[0].user, published[0].start_ms), (JP, 420));
        assert_eq!(published[0].transcript, "complete 0");
        assert_eq!(published[0].wav, wav_pcm16(expected));
        listener.flush_progress(&mut |p| {
            advance(&ear, &mut active, p, 7, &intake, directory.path());
        });
        assert!(
            queue.try_recv().is_err(),
            "shutdown must not republish the turn"
        );
    }

    #[test]
    fn failed_online_owner_is_not_retried_or_lost_when_another_user_finishes() {
        let ear = Meter {
            fail_first: true,
            ..Meter::default()
        };
        let mut active = None;
        let mut listener = Listener::default();
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let original = listen(ticks(JP, 0, &[(false, 600), (true, 800)]));
        let mut emit = |p| advance(&ear, &mut active, p, 7, &intake, directory.path());
        for moment in ticks(JP, 0, &[(false, 600), (true, 800)]) {
            listener.hear_progress(moment, &mut emit);
        }
        assert_eq!(ear.live.get(), 0, "failed session released immediately");
        for moment in ticks(OTHER, 0, &[(false, 600), (true, 800), (false, 1200)]) {
            listener.hear_progress(moment, &mut emit);
        }
        listener.hear_progress(
            Moment {
                at_ms: 1400,
                heard: vec![Heard::Left { user: JP }],
            },
            &mut emit,
        );
        listener.flush_progress(&mut emit);
        assert!(active.is_none());
        assert_eq!(ear.peak.get(), 1);
        assert_eq!(ear.live.get(), 0);
        assert_eq!(
            ear.attempts.borrow().len(),
            2,
            "failed owner was not batch-retried"
        );
        assert_eq!(*ear.finished.borrow(), [1]);
        let Ok(Work::Utterance(other)) = queue.try_recv() else {
            panic!("unrelated user missing")
        };
        assert_eq!(other.user, OTHER);
        assert_eq!(other.transcript, "complete 1");
        assert!(
            queue.try_recv().is_err(),
            "failure cannot become invented success"
        );
        let path = directory
            .path()
            .join(format!("7-{JP}-{}.wav", original[0].start_ms));
        assert_eq!(
            std::fs::read(path).unwrap(),
            wav_pcm16(&original[0].samples)
        );
    }

    #[derive(Default)]
    struct Meter {
        live: std::cell::Cell<usize>,
        peak: std::cell::Cell<usize>,
        attempts: std::cell::RefCell<Vec<Vec<f32>>>,
        finished: std::cell::RefCell<Vec<usize>>,
        fail_first: bool,
    }
    struct MeterSession<'a> {
        owner: &'a Meter,
        id: usize,
    }
    impl Drop for MeterSession<'_> {
        fn drop(&mut self) {
            self.owner.live.set(self.owner.live.get() - 1);
        }
    }
    impl Transcribe for Meter {
        fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
            let id = self.attempts.borrow().len();
            self.attempts.borrow_mut().push(Vec::new());
            self.live.set(self.live.get() + 1);
            self.peak.set(self.peak.get().max(self.live.get()));
            Ok(Box::new(MeterSession { owner: self, id }))
        }
    }
    impl Transcription for MeterSession<'_> {
        fn push(&mut self, samples: &[f32]) -> Result<()> {
            self.owner.attempts.borrow_mut()[self.id].extend_from_slice(samples);
            if self.owner.fail_first && self.id == 0 {
                anyhow::bail!("injected early error");
            }
            Ok(())
        }
        fn finish(self: Box<Self>) -> Result<String> {
            self.owner.finished.borrow_mut().push(self.id);
            Ok(format!("complete {}", self.id))
        }
    }

    #[test]
    fn one_live_session_even_for_stranded_users_and_nonowner_completion() {
        let ear = Meter::default();
        // Type inferred from the actual adapter, so this identical test also
        // runs on f752's per-user runtime without a mechanical runtime shim.
        let mut active = Default::default();
        let mut listener = Listener::default();
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let mut captured = Vec::new();
        let mut emit = |progress: Progress| {
            if let Progress::Finished(ref s) = progress {
                captured.push((s.user, s.start_ms, s.samples.clone()));
            }
            advance(&ear, &mut active, progress, 7, &intake, directory.path());
        };
        // JP strands an active utterance. OTHER speaks while it remains open.
        for moment in ticks(JP, 0, &[(false, 600), (true, 800)]) {
            listener.hear_progress(moment, &mut emit);
        }
        assert_eq!(ear.live.get(), 1);
        assert!(
            !ear.attempts.borrow()[0].is_empty(),
            "single speaker remains online"
        );
        for moment in ticks(OTHER, 0, &[(false, 600), (true, 800)]) {
            listener.hear_progress(moment, &mut emit);
        }
        assert!(queue.try_recv().is_err(), "no partial publication");
        for moment in ticks(OTHER, 1400, &[(false, 1200)]) {
            listener.hear_progress(moment, &mut emit);
        }
        // The old online owner's later nonzero-offset suffix must not begin
        // a new partial session. Its final batch must start from full PCM.
        for moment in ticks(JP, 1400, &[(true, 200)]) {
            listener.hear_progress(moment, &mut emit);
        }
        listener.hear_progress(
            Moment {
                at_ms: 1600,
                heard: vec![Heard::Left { user: JP }],
            },
            &mut emit,
        );
        for moment in ticks(OTHER, 2600, &[(false, 600), (true, 800), (false, 1200)]) {
            listener.hear_progress(moment, &mut emit);
        }
        listener.flush_progress(&mut emit);
        assert!(
            ear.peak.get() <= 1,
            "more than one Transcription object alive"
        );
        assert_eq!(ear.live.get(), 0);
        assert_eq!(captured.len(), 3);
        assert_eq!(
            ear.attempts.borrow().len(),
            4,
            "one abandoned prefix, three complete attempts"
        );
        assert_eq!(*ear.finished.borrow(), [1, 2, 3]);
        for ((user, start, pcm), id) in captured.iter().zip([1, 2, 3]) {
            // Full exact PCM, then only the trimmed trailing silence.
            heard_utterance_then_trimmed_silence(&ear.attempts.borrow()[id], pcm);
            let Ok(Work::Utterance(item)) = queue.try_recv() else {
                panic!("final utterance missing")
            };
            assert_eq!((item.user, item.start_ms), (*user, *start));
            assert_eq!(item.wav, wav_pcm16(pcm));
            assert_eq!(item.transcript, format!("complete {id}"));
        }
        let attempts = ear.attempts.borrow();
        assert!(attempts[0].len() < attempts[2].len());
        assert_eq!(attempts[0], attempts[2][..attempts[0].len()]);
        assert!(queue.try_recv().is_err());
    }

    #[test]
    fn normal_vad_maximum_fits_listening_room_without_truncation() {
        use mary::models::voxtral::config::{
            delay_tokens, N_FFT, N_LEFT_PAD_TOKENS, OFFLINE_BUFFER_TOKENS, SAMPLES_PER_TOK,
        };
        let tail =
            (delay_tokens(480) + 1 + OFFLINE_BUFFER_TOKENS) * SAMPLES_PER_TOK + SAMPLES_PER_TOK;
        let room =
            (mary::hear::MAX_TOKENS - N_LEFT_PAD_TOKENS - 1) * SAMPLES_PER_TOK - tail - N_FFT;
        assert!(
            room > 28 * RATE + TICK,
            "normal VAD segments must not fill Listening"
        );
    }

    #[derive(Default)]
    struct Recorded {
        sessions: std::cell::RefCell<Vec<Vec<f32>>>,
        finished: std::cell::RefCell<Vec<usize>>,
    }
    struct Recording<'a> {
        owner: &'a Recorded,
        id: usize,
    }
    impl Transcribe for Recorded {
        fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
            let id = self.sessions.borrow().len();
            self.sessions.borrow_mut().push(Vec::new());
            Ok(Box::new(Recording { owner: self, id }))
        }
    }
    impl Transcription for Recording<'_> {
        fn push(&mut self, samples: &[f32]) -> Result<()> {
            self.owner.sessions.borrow_mut()[self.id].extend_from_slice(samples);
            Ok(())
        }
        fn finish(self: Box<Self>) -> Result<String> {
            self.owner.finished.borrow_mut().push(self.id);
            Ok(format!("session {}", self.id))
        }
    }

    /// What a session heard is the utterance, bit for bit, then nothing but
    /// the trailing silence its close trimmed: the scripts here are silent
    /// with zeros, and the trim keeps 200 ms of an 800 ms close.
    fn heard_utterance_then_trimmed_silence(session: &[f32], utterance: &[f32]) {
        assert!(session.len() >= utterance.len(), "session missed audio");
        assert_eq!(
            session[..utterance.len()]
                .iter()
                .map(|x| x.to_bits())
                .collect::<Vec<_>>(),
            utterance.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
            "fed PCM differs from captured segment"
        );
        let trailing = &session[utterance.len()..];
        assert!(
            trailing.iter().all(|&x| x == 0.0),
            "only silence past the end"
        );
        assert!(trailing.len() < RATE * (END_SILENCE_MS - 200) / 1000 + 1);
    }

    fn exact_progress(moments: Vec<Moment>) -> usize {
        let owner = Recorded::default();
        let mut active = None;
        let mut listener = Listener::default();
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let mut completed = Vec::new();
        let mut emit = |progress: Progress| {
            if let Progress::Finished(ref spoken) = progress {
                completed.push((spoken.user, spoken.start_ms, spoken.samples.clone()));
            }
            advance(&owner, &mut active, progress, 7, &intake, directory.path());
        };
        for moment in moments {
            listener.hear_progress(moment, &mut emit);
        }
        listener.flush_progress(&mut emit);
        assert!(active.is_none(), "borrowed session survived final flush");
        let finished = owner.finished.borrow();
        assert_eq!(finished.len(), completed.len());
        for ((user, start, samples), &id) in completed.iter().zip(finished.iter()) {
            heard_utterance_then_trimmed_silence(&owner.sessions.borrow()[id], samples);
            let Ok(Work::Utterance(item)) = queue.try_recv() else {
                panic!("missing finalized intake")
            };
            assert_eq!((item.user, item.start_ms), (*user, *start));
            assert_eq!(item.transcript, format!("session {id}"));
            assert_eq!(item.wav, wav_pcm16(samples));
        }
        assert!(queue.try_recv().is_err());
        completed.len()
    }

    #[test]
    fn committed_pcm_matches_capture_on_resume_trim_max_partial_gap_left_and_flush() {
        assert_eq!(
            exact_progress(ticks(
                JP,
                0,
                &[
                    (false, 600),
                    (true, 800),
                    (false, 500),
                    (true, 600),
                    (false, 1200),
                    (true, 900),
                    (false, 1200),
                ]
            )),
            2,
            "resume keeps intervening silence; final close trims only its tail"
        );
        assert_eq!(
            exact_progress(ticks(JP, 0, &[(false, 600), (true, 29000), (false, 1200),])),
            2,
            "max-duration close starts a separate session"
        );
        let mut partial = ticks(JP, 0, &[(false, 600), (true, 800)]);
        partial.push(Moment {
            at_ms: 1400,
            heard: vec![Heard::Audio {
                user: JP,
                samples: vec![1234; 17],
            }],
        });
        assert_eq!(exact_progress(partial), 1, "flush preserves partial frame");
        let mut gap = ticks(JP, 0, &[(false, 600), (true, 800)]);
        gap.extend(ticks(JP, 6400, &[(false, 600), (true, 800)]));
        gap.push(Moment {
            at_ms: 7800,
            heard: vec![Heard::Left { user: JP }],
        });
        assert_eq!(exact_progress(gap), 2, "gap and Left finalize separately");
    }

    #[test]
    fn arbitrary_single_feed_and_interleaved_users_keep_session_order() {
        let mut moments = ticks(JP, 0, &[(false, 600), (true, 600)]);
        // This ONE feed closes the already committed utterance, opens and
        // closes another, and leaves a third active. No callback-size premise.
        let samples = [(false, 1200), (true, 900), (false, 1200), (true, 900)]
            .into_iter()
            .flat_map(|(loud, ms)| {
                if loud {
                    tone(ms).into_iter().flatten().collect::<Vec<_>>()
                } else {
                    vec![0; RATE * ms / 1000]
                }
            })
            .collect();
        moments.push(Moment {
            at_ms: 1200,
            heard: vec![Heard::Audio { user: JP, samples }],
        });
        assert_eq!(exact_progress(moments), 3);
        let a = ticks(
            JP,
            0,
            &[(false, 600), (true, 1400), (false, 1200), (true, 600)],
        );
        let b = ticks(
            OTHER,
            0,
            &[(false, 600), (true, 800), (false, 1200), (true, 1200)],
        );
        let interleaved = a
            .into_iter()
            .zip(b)
            .map(|(mut a, b)| {
                a.heard.extend(b.heard);
                a
            })
            .collect();
        assert_eq!(
            exact_progress(interleaved),
            4,
            "distinct concurrent and repeated sessions"
        );
    }

    #[test]
    fn online_failure_keeps_whole_audio_and_next_utterance_resets() {
        struct FailsFirst(std::cell::Cell<bool>);
        struct Failing;
        impl Transcription for Failing {
            fn push(&mut self, _: &[f32]) -> Result<()> {
                anyhow::bail!("injected push failure")
            }
            fn finish(self: Box<Self>) -> Result<String> {
                panic!("failed stream must not finish")
            }
        }
        impl Transcribe for FailsFirst {
            fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
                if !self.0.replace(true) {
                    Ok(Box::new(Failing))
                } else {
                    Ok(Box::new(FixedSession(Some(Ok("next utterance".into())))))
                }
            }
        }
        let script = [
            (false, 600),
            (true, 800),
            (false, 1200),
            (true, 800),
            (false, 1200),
        ];
        let expected = listen(ticks(JP, 0, &script));
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let (heard, moments) = mpsc::channel();
        for moment in ticks(JP, 0, &script) {
            heard.send(moment).unwrap();
        }
        drop(heard);
        hear(
            moments,
            None,
            || Ok(Box::new(FailsFirst(std::cell::Cell::new(false)))),
            7,
            &intake,
            directory.path(),
        );
        let path = directory
            .path()
            .join(format!("7-{JP}-{}.wav", expected[0].start_ms));
        assert_eq!(
            std::fs::read(path).unwrap(),
            wav_pcm16(&expected[0].samples)
        );
        let Ok(Work::Utterance(item)) = queue.try_recv() else {
            panic!("second utterance missing")
        };
        assert_eq!(item.transcript, "next utterance");
        assert_eq!(item.wav, wav_pcm16(&expected[1].samples));
        assert!(queue.try_recv().is_err());
    }

    // The actual owner loop must process PCM while the sender is still speaking,
    // but it must not publish an utterance until the unchanged VAD closes it.
    #[test]
    fn owner_pushes_before_finalization_without_partial_intake() {
        struct Online(mpsc::Sender<()>);
        struct OnlineSession(mpsc::Sender<()>);
        impl Transcribe for Online {
            fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
                Ok(Box::new(OnlineSession(self.0.clone())))
            }
        }
        impl Transcription for OnlineSession {
            fn push(&mut self, _: &[f32]) -> Result<()> {
                let _ = self.0.send(());
                Ok(())
            }
            fn finish(self: Box<Self>) -> Result<String> {
                Ok("complete words".into())
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let (heard, moments) = mpsc::channel();
        let (pushed, progress) = mpsc::channel();
        let feeder = std::thread::spawn(move || {
            for moment in ticks(JP, 0, &[(false, 600), (true, 1200)]) {
                heard.send(moment).unwrap();
            }
            let online = progress
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok();
            let partial = queue.try_recv().is_ok();
            for moment in ticks(JP, 1800, &[(false, 1200)]) {
                heard.send(moment).unwrap();
            }
            drop(heard);
            (online, partial, queue)
        });
        hear(
            moments,
            None,
            || Ok(Box::new(Online(pushed))),
            7,
            &intake,
            directory.path(),
        );
        let (online, partial, queue) = feeder.join().unwrap();
        assert!(online, "no PCM reached recognition before VAD finalization");
        assert!(!partial, "partial transcript escaped to intake");
        let Ok(Work::Utterance(utterance)) = queue.try_recv() else {
            panic!("final intake missing")
        };
        assert_eq!(utterance.transcript, "complete words");
        assert!(queue.try_recv().is_err());
    }

    /// A transcriber whose sessions have heard `words` as soon as they hear
    /// anything, with text running `settle_ms` behind the audio.
    struct Says {
        words: &'static str,
        settle_ms: usize,
    }
    struct Saying(&'static str, bool);
    impl Transcribe for Says {
        fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
            Ok(Box::new(Saying(self.words, false)))
        }
        fn settle_ms(&self) -> usize {
            self.settle_ms
        }
    }
    impl Transcription for Saying {
        fn push(&mut self, samples: &[f32]) -> Result<()> {
            self.1 |= !samples.is_empty();
            Ok(())
        }
        fn finish(self: Box<Self>) -> Result<String> {
            Ok(self.0.to_owned())
        }
        fn heard(&self) -> &str {
            if self.1 {
                self.0
            } else {
                ""
            }
        }
    }

    /// `moments` through the hearing loop, one at a time: each utterance
    /// published, with the end of the moment it was published after.
    fn published_after(ear: &dyn Transcribe, moments: Vec<Moment>) -> Vec<(u64, Utterance)> {
        let mut active = None;
        let mut listener = Listener::default();
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let mut published = Vec::new();
        for moment in moments {
            let end_ms = moment.at_ms + 20;
            hear_moment(
                ear,
                &mut active,
                &mut listener,
                moment,
                7,
                &intake,
                directory.path(),
            );
            while let Ok(work) = queue.try_recv() {
                if let Work::Utterance(utterance) = work {
                    published.push((end_ms, utterance));
                }
            }
        }
        listener
            .flush_progress(&mut |p| advance(ear, &mut active, p, 7, &intake, directory.path()));
        while let Ok(work) = queue.try_recv() {
            if let Work::Utterance(utterance) = work {
                published.push((u64::MAX, utterance));
            }
        }
        assert!(active.is_none());
        published
    }

    /// A transcriber whose sessions write each of `words` once they have
    /// heard its many milliseconds of audio: text that grows as the speaker
    /// goes on.
    struct Speaks {
        words: &'static [(usize, &'static str)],
    }
    struct Speaking {
        words: &'static [(usize, &'static str)],
        fed: usize,
        text: String,
    }
    impl Transcribe for Speaks {
        fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
            Ok(Box::new(Speaking {
                words: self.words,
                fed: 0,
                text: String::new(),
            }))
        }
    }
    impl Transcription for Speaking {
        fn push(&mut self, samples: &[f32]) -> Result<()> {
            let before = self.fed * 1000 / RATE;
            self.fed += samples.len();
            let now = self.fed * 1000 / RATE;
            for (at, words) in self.words {
                if before < *at && *at <= now {
                    self.text += words;
                }
            }
            Ok(())
        }
        fn finish(self: Box<Self>) -> Result<String> {
            Ok(self.words.iter().map(|(_, words)| *words).collect())
        }
        fn heard(&self) -> &str {
            &self.text
        }
    }

    /// `moments` through the hearing loop, one at a time: everything that
    /// went to intake, with the end of the moment it went after.
    fn intake_after(ear: &dyn Transcribe, moments: Vec<Moment>) -> Vec<(u64, Work)> {
        let mut active = None;
        let mut listener = Listener::default();
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let mut sent = Vec::new();
        for moment in moments {
            let end_ms = moment.at_ms + 20;
            hear_moment(
                ear,
                &mut active,
                &mut listener,
                moment,
                7,
                &intake,
                directory.path(),
            );
            sent.extend(queue.try_iter().map(|work| (end_ms, work)));
        }
        listener
            .flush_progress(&mut |p| advance(ear, &mut active, p, 7, &intake, directory.path()));
        sent.extend(queue.try_iter().map(|work| (u64::MAX, work)));
        assert!(active.is_none());
        sent
    }

    /// JP, 2026-10-10: a finished sentence does not wait for silence. Two
    /// sentences without a pause between them: the first goes to intake as
    /// soon as the words go on past it, while the speaker is still talking,
    /// text only; the utterance closes after the second as before and holds
    /// both, transcript and audio, whole.
    #[test]
    fn a_sentence_the_speaker_talks_past_is_published_before_they_stop() {
        // Speech 600..3000 ms with no pause; the utterance begins at 420 ms
        // (preroll), so the session has heard `ms` of audio at 420 + ms.
        let ear = Speaks {
            words: &[(1000, "Hello there."), (1300, " How"), (2200, " are you?")],
        };
        let script = [(false, 600), (true, 2400), (false, 1200)];
        let sent = intake_after(&ear, ticks(JP, 0, &script));
        let expected = listen(ticks(JP, 0, &script));
        assert_eq!(expected.len(), 1);
        assert_eq!(sent.len(), 2, "one sentence, then the utterance");

        let (at, Work::Sentence(sentence)) = &sent[0] else {
            panic!("the first sentence did not go first")
        };
        assert_eq!(sentence.text, "Hello there.");
        assert_eq!(
            *at,
            420 + 1300,
            "as soon as the words went on past it, while the speaker talks"
        );
        assert!(*at < 3000, "before the speaker stopped");
        assert_eq!(
            (sentence.channel, sentence.user, sentence.start_ms),
            (7, JP, expected[0].start_ms)
        );
        assert_eq!(sentence.heard_ms, expected[0].start_ms + 1300);

        let (at, Work::Utterance(utterance)) = &sent[1] else {
            panic!("the utterance did not close")
        };
        // The last sentence closes with the sentence silence, as before.
        assert_eq!(*at, 3000 + SENTENCE_SILENCE_MS as u64);
        assert_eq!(utterance.transcript, "Hello there. How are you?");
        assert_eq!(
            (utterance.user, utterance.start_ms),
            (JP, expected[0].start_ms)
        );
        assert_eq!(utterance.wav, wav_pcm16(&expected[0].samples));
    }

    /// Several sentences, each published once and in order; nothing the
    /// words have not gone on past, and nothing again after the utterance.
    #[test]
    fn each_sentence_goes_once_in_order_and_the_last_waits() {
        let ear = Speaks {
            words: &[
                (500, "One."),
                (700, " Two!"),
                (900, " Three? Four"),
                (1500, " five."),
            ],
        };
        let script = [(false, 600), (true, 2000), (false, 1200)];
        let sent = intake_after(&ear, ticks(JP, 0, &script));
        let sentences: Vec<(u64, &str)> = sent
            .iter()
            .filter_map(|(at, work)| match work {
                Work::Sentence(sentence) => Some((*at, sentence.text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            sentences,
            [
                (420 + 700, "One."),
                (420 + 900, "Two!"),
                (420 + 900, "Three?")
            ]
        );
        let utterances: Vec<&str> = sent
            .iter()
            .filter_map(|(_, work)| match work {
                Work::Utterance(utterance) => Some(utterance.transcript.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(utterances, ["One. Two! Three? Four five."]);
        assert!(matches!(sent.last(), Some((_, Work::Utterance(_)))));
    }

    #[test]
    fn a_sentence_is_passed_once_more_words_follow_it() {
        let ends = |words: &str| -> Vec<String> {
            passed_sentence_ends(words)
                .into_iter()
                .map(|end| words[..end].to_owned())
                .collect()
        };
        assert_eq!(ends("Done. And"), ["Done."]);
        assert_eq!(
            ends("Really? Yes! Good. Then"),
            ["Really?", "Really? Yes!", "Really? Yes! Good."]
        );
        assert_eq!(ends("He said \"stop.\" Then"), ["He said \"stop.\""]);
        assert_eq!(
            ends("\u{305d}\u{3046}\u{3002}\u{306f}\u{3044}"),
            ["\u{305d}\u{3046}\u{3002}"]
        );
        // Not yet: nothing after it, or only space so far.
        assert!(ends("Done.").is_empty());
        assert!(ends("Done. ").is_empty());
        // Not an end: an ellipsis, or a mark inside a word.
        assert!(ends("so... then").is_empty());
        assert!(ends("it is 3.5 metres").is_empty());
        // A doubled mark ends once, after the last.
        assert_eq!(ends("What?! No"), ["What?!"]);
    }

    #[test]
    fn a_finished_sentence_is_published_after_a_short_silence() {
        // Speech 600..1400 ms, then silence; it ends a sentence.
        let ear = Says {
            words: "That is all I wanted to say.",
            settle_ms: 0,
        };
        let script = [(false, 600), (true, 800), (false, 1200)];
        let published = published_after(&ear, ticks(JP, 0, &script));
        assert_eq!(published.len(), 1);
        let (at, utterance) = &published[0];
        assert_eq!(
            *at,
            1400 + SENTENCE_SILENCE_MS as u64,
            "after 300 ms, not 800"
        );
        assert_eq!(utterance.transcript, "That is all I wanted to say.");
        // The same utterance the 800 ms close would have kept: preroll from
        // 420 ms, speech, and a 200 ms tail.
        let expected = listen(ticks(JP, 0, &script));
        assert_eq!(
            (utterance.user, utterance.start_ms),
            (JP, expected[0].start_ms)
        );
        assert_eq!(utterance.wav, wav_pcm16(&expected[0].samples));

        // Questions and exclamations end sentences too, and a long thought
        // arrives one sentence at a time.
        let ear = Says {
            words: "Did you hear that?",
            settle_ms: 0,
        };
        let script = [
            (false, 600),
            (true, 800),
            (false, 400),
            (true, 800),
            (false, 1200),
        ];
        let published = published_after(&ear, ticks(JP, 0, &script));
        let at: Vec<u64> = published.iter().map(|(at, _)| *at).collect();
        assert_eq!(at, [1700, 2900]);
    }

    #[test]
    fn an_unfinished_clause_waits_for_the_full_silence() {
        let ear = Says {
            words: "and then I thought that maybe",
            settle_ms: 0,
        };
        let script = [
            (false, 600),
            (true, 800),
            (false, 400),
            (true, 800),
            (false, 1200),
        ];
        let published = published_after(&ear, ticks(JP, 0, &script));
        // The 400 ms pause, over the 300 ms sentence silence, does not split
        // it; the 800 ms close still ends it.
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].0, 2600 + END_SILENCE_MS as u64);
        let expected = listen(ticks(JP, 0, &script));
        assert_eq!(published[0].1.wav, wav_pcm16(&expected[0].samples));

        // A trailing ellipsis is a thought trailing off.
        let ear = Says {
            words: "so I was wondering...",
            settle_ms: 0,
        };
        let published = published_after(
            &ear,
            ticks(JP, 0, &[(false, 600), (true, 800), (false, 1200)]),
        );
        assert_eq!(published[0].0, 1400 + END_SILENCE_MS as u64);
    }

    #[test]
    fn a_sentence_end_waits_until_the_transcriber_can_have_written_the_last_word() {
        // Text 600 ms behind the audio: the period it shows after 300 ms may
        // belong to an earlier sentence, so the early end waits for 600.
        let ear = Says {
            words: "One sentence.",
            settle_ms: 600,
        };
        let published = published_after(
            &ear,
            ticks(JP, 0, &[(false, 600), (true, 800), (false, 1200)]),
        );
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].0, 2000);
        // A transcriber slower than the full silence changes nothing.
        let ear = Says {
            words: "One sentence.",
            settle_ms: 2000,
        };
        let published = published_after(
            &ear,
            ticks(JP, 0, &[(false, 600), (true, 800), (false, 1200)]),
        );
        assert_eq!(published[0].0, 1400 + END_SILENCE_MS as u64);
    }

    #[test]
    fn sentence_ends_are_read_from_the_last_words() {
        for done in [
            "Done.",
            "Really?",
            "Wow!",
            "He said \"stop.\"",
            "(I think so.) ",
            "\u{305d}\u{3046}\u{3002}",
        ] {
            assert!(ends_sentence(done), "{done:?}");
        }
        for open in [
            "",
            "and then",
            "Mr. Smith said",
            "so...",
            "well\u{2026}",
            "I mean,",
        ] {
            assert!(!ends_sentence(open), "{open:?}");
        }
    }

    /// `ms` of a 220 Hz tone, loud enough to be speech, as ticks of samples.
    fn tone(ms: usize) -> Vec<Vec<i16>> {
        let samples: Vec<i16> = (0..RATE * ms / 1000)
            .map(|i| {
                let t = i as f32 / RATE as f32;
                ((t * 220.0 * std::f32::consts::TAU).sin() * 0.3 * 32767.0) as i16
            })
            .collect();
        samples.chunks(TICK).map(<[i16]>::to_vec).collect()
    }

    /// A stream of ticks for one user from `at_ms`, one every 20 ms: silence
    /// for `quiet` ms, then speech for `loud` ms, and so on.
    fn ticks(user: u64, at_ms: u64, script: &[(bool, usize)]) -> Vec<Moment> {
        let mut moments = Vec::new();
        let mut at_ms = at_ms;
        for &(loud, ms) in script {
            let heard: Vec<Heard> = if loud {
                tone(ms)
                    .into_iter()
                    .map(|samples| Heard::Audio { user, samples })
                    .collect()
            } else {
                (0..ms / 20).map(|_| Heard::Silence { user }).collect()
            };
            for heard in heard {
                moments.push(Moment {
                    at_ms,
                    heard: vec![heard],
                });
                at_ms += 20;
            }
        }
        moments
    }

    fn listen(moments: Vec<Moment>) -> Vec<Spoken> {
        let mut listener = Listener::default();
        let mut spoken = Vec::new();
        for moment in moments {
            listener.hear(moment, &mut |s| spoken.push(s));
        }
        listener.flush(&mut |s| spoken.push(s));
        spoken
    }

    /// Everybody Discord names is heard, each as themselves, and the bot
    /// never: its SSRC is forgotten once the driver says it is the bot's, and
    /// so is the new one after a reconnect. An SSRC Discord names nobody for
    /// is never even looked up.
    #[test]
    fn everybody_but_the_bot_is_heard_each_as_themselves() {
        let mut ears = Ears::default();
        ears.speaking(9, Some(BOT));
        ears.connected(9);
        ears.speaking(1, Some(JP));
        ears.speaking(2, Some(OTHER));
        ears.speaking(3, None);
        let loud = tone(20).remove(0);
        let asked = std::cell::RefCell::new(BTreeSet::new());
        let talking = std::cell::Cell::new(false);
        let sent = |ssrc: u32| {
            asked.borrow_mut().insert(ssrc);
            if talking.get() {
                Sent::Audio(loud.as_slice())
            } else {
                Sent::Silent
            }
        };

        // Everybody is quiet for 600 ms, then talks for 1.4 s.
        let mut listener = Listener::default();
        let mut spoken = Vec::new();
        for i in 0..100 {
            talking.set(i >= 30);
            let heard = ears.tick(&sent);
            let of = |user| {
                if talking.get() {
                    Heard::Audio {
                        user,
                        samples: loud.clone(),
                    }
                } else {
                    Heard::Silence { user }
                }
            };
            assert_eq!(heard.len(), 2);
            assert!(heard.contains(&of(JP)) && heard.contains(&of(OTHER)));
            listener.hear(
                Moment {
                    at_ms: 20 * i,
                    heard,
                },
                &mut |s| spoken.push(s),
            );
        }
        assert_eq!(*asked.borrow(), BTreeSet::from([1, 2]));
        listener.flush(&mut |s| spoken.push(s));
        let users: BTreeSet<u64> = spoken.iter().map(|s| s.user).collect();
        assert_eq!(spoken.len(), 2, "one utterance each");
        assert_eq!(users, BTreeSet::from([JP, OTHER]));

        // The driver reconnects with another SSRC, which Discord then names
        // as the bot's: it is not heard either.
        ears.connected(5);
        ears.speaking(5, Some(BOT));
        asked.borrow_mut().clear();
        assert_eq!(ears.tick(&sent).len(), 2);
        assert_eq!(*asked.borrow(), BTreeSet::from([1, 2]));

        // Discord gives JP's old SSRC to OTHER, who has one SSRC at a time.
        ears.speaking(1, Some(OTHER));
        talking.set(false);
        assert_eq!(ears.tick(&sent), [Heard::Silence { user: OTHER }]);

        // JP comes back on a new SSRC; leaving forgets it.
        ears.speaking(4, Some(JP));
        assert_eq!(ears.tick(&sent).len(), 2);
        assert!(ears.left(JP));
        assert_eq!(ears.tick(&sent), [Heard::Silence { user: OTHER }]);
        assert!(!ears.left(BOT), "the bot was never heard");
    }

    /// Discord hands over what the transcriber hears: mono at [`RATE`],
    /// Voxtral's rate.
    #[test]
    fn songbird_decodes_to_what_voxtral_hears() {
        let songbird::driver::DecodeMode::Decode(decode) = decode_mode() else {
            panic!("hearing decodes");
        };
        assert_eq!(decode.channels, songbird::driver::Channels::Mono);
        assert_eq!(u32::from(decode.sample_rate) as usize, RATE);
    }

    /// A tick stream as songbird hands it over: silence as silent ticks
    /// (Discord clients stop sending), speech as audio. Two bursts are two
    /// utterances, timed from the stream's first tick.
    #[test]
    fn a_tick_stream_segments_into_utterances() {
        let origin = 1_790_000_000_000;
        let spoken = listen(ticks(
            JP,
            origin,
            &[
                (false, 1000),
                (true, 1200),
                (false, 1200),
                (true, 1000),
                (false, 1200),
            ],
        ));
        assert_eq!(spoken.len(), 2, "one utterance per burst");
        // Each begins at its burst, less the segmenter's 240 ms pre-roll.
        for (spoken, burst_ms) in spoken.iter().zip([1000, 3400]) {
            let start = spoken.start_ms - origin;
            assert!(
                (burst_ms - 300..=burst_ms).contains(&start),
                "began at {start} ms, the burst at {burst_ms} ms"
            );
            assert!(spoken.samples.len() > RATE / 2, "{}", spoken.samples.len());
        }
    }

    /// A stream that stops coming without silence (its SSRC dropped) ends
    /// what was being said when it comes back, or when the user leaves.
    #[test]
    fn a_stalled_or_departed_stream_finishes_its_utterance() {
        let origin = 1_790_000_000_000;
        let mut moments = ticks(JP, origin, &[(false, 600), (true, 800)]);
        // Nothing for five seconds, then silence again.
        moments.extend(ticks(JP, origin + 6_400, &[(false, 100)]));
        let spoken = listen(moments);
        assert_eq!(spoken.len(), 1);
        assert!(spoken[0].start_ms < origin + 600);

        let mut listener = Listener::default();
        let mut heard = Vec::new();
        for moment in ticks(JP, origin, &[(false, 600), (true, 800)]) {
            listener.hear(moment, &mut |s| heard.push(s));
        }
        assert!(heard.is_empty(), "still speaking");
        listener.hear(
            Moment {
                at_ms: origin + 1_400,
                heard: vec![Heard::Left { user: JP }],
            },
            &mut |s| heard.push(s),
        );
        assert_eq!(heard.len(), 1, "leaving finishes it");
        assert!(listener.streams.is_empty());
    }

    /// The audio is kept as 16 kHz mono 16-bit PCM, exactly as heard.
    #[test]
    fn the_audio_is_kept_exactly() {
        let heard: Vec<i16> = vec![0, 1, -1, 32767, -32768, 1234, -4321];
        let samples: Vec<f32> = heard.iter().map(|&s| f32::from(s) / 32768.0).collect();
        let wav = wav_pcm16(&samples);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        let back: Vec<i16> = wav[44..]
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        assert_eq!(back, heard);
    }

    struct Fixed(std::cell::RefCell<Vec<Result<String>>>);
    struct FixedSession(Option<Result<String>>);
    impl Transcription for FixedSession {
        fn push(&mut self, _: &[f32]) -> Result<()> {
            Ok(())
        }
        fn finish(mut self: Box<Self>) -> Result<String> {
            self.0.take().unwrap()
        }
    }

    impl Transcribe for Fixed {
        fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
            Ok(Box::new(FixedSession(Some(self.0.borrow_mut().remove(0)))))
        }
    }

    /// A voice message is heard while nobody speaks in the call (no tick
    /// comes at all): cut where its speaker pauses, each piece transcribed,
    /// and all their words go to intake as one utterance of its author in
    /// its own channel at the moment it was sent, with the whole recording.
    #[test]
    fn a_voice_message_is_heard_by_the_same_transcriber() {
        let directory = tempfile::tempdir().unwrap();
        let unstored = directory.path().join(intake::UNSTORED_SPEECH);
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let (heard, moments) = mpsc::channel::<Moment>();
        let (post, voice_messages) = mpsc::channel();
        let text_channel = 100000000000000200;
        let script = [
            (false, 600),
            (true, 800),
            (false, 1200),
            (true, 800),
            (false, 1200),
        ];
        let samples: Vec<f32> = ticks(JP, 0, &script)
            .into_iter()
            .flat_map(|moment| match moment.heard.into_iter().next() {
                Some(Heard::Audio { samples, .. }) => {
                    samples.iter().map(|&s| s as f32 / 32768.0).collect()
                }
                _ => vec![0.0; TICK],
            })
            .collect();
        assert_eq!(cut(&samples).len(), 2, "two pieces, cut at the pause");
        let recording = triblespace::prelude::Id::new([7; 16]).unwrap();
        post.send(VoiceMessage {
            channel: text_channel,
            user: JP,
            start_ms: 1_790_000_000_000,
            attachment: recording,
            samples: samples.clone(),
        })
        .unwrap();
        let hearing = std::thread::spawn(move || {
            let load = || -> Result<Box<dyn Transcribe>> {
                Ok(Box::new(Fixed(std::cell::RefCell::new(vec![
                    Ok(" so happy ".to_owned()),
                    Ok("the doctor came ".to_owned()),
                ]))))
            };
            hear(moments, Some(voice_messages), load, 7, &intake, &unstored);
        });
        let Ok(Work::Utterance(utterance)) = queue.recv_timeout(std::time::Duration::from_secs(5))
        else {
            panic!("the voice message goes to intake");
        };
        drop(heard);
        hearing.join().unwrap();
        assert_eq!(
            (utterance.channel, utterance.user, utterance.start_ms),
            (text_channel, JP, 1_790_000_000_000)
        );
        assert_eq!(utterance.transcript, "so happy the doctor came");
        assert!(
            utterance.wav.is_empty(),
            "the recording is not stored again ({} bytes)",
            utterance.wav.len()
        );
        assert_eq!(
            utterance.attachment,
            Some(recording),
            "it stands for the audio"
        );
        assert!(queue.try_recv().is_err());
    }

    /// A transcriber that hears what it is given in order, and while it
    /// finishes its first piece, somebody starts talking in the call: their
    /// whole utterance arrives as moments.
    struct Interrupted {
        words: std::cell::RefCell<std::collections::VecDeque<&'static str>>,
        live: std::cell::RefCell<Option<(mpsc::Sender<Moment>, Vec<Moment>)>>,
    }
    struct InterruptedSession<'a>(&'a Interrupted, &'static str);
    impl Transcribe for Interrupted {
        fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
            let words = self.words.borrow_mut().pop_front().expect("no more pieces");
            Ok(Box::new(InterruptedSession(self, words)))
        }
    }
    impl Transcription for InterruptedSession<'_> {
        fn push(&mut self, _: &[f32]) -> Result<()> {
            Ok(())
        }
        fn finish(self: Box<Self>) -> Result<String> {
            if let Some((sender, moments)) = self.0.live.borrow_mut().take() {
                for moment in moments {
                    sender.send(moment).unwrap();
                }
            }
            Ok(self.1.to_owned())
        }
    }

    /// A long voice message does not hold up the call: it is transcribed a
    /// piece at a time, and what is said in the call meanwhile is heard and
    /// stored between its pieces, before the voice message is.
    #[test]
    fn the_call_is_heard_between_the_pieces_of_a_voice_message() {
        let directory = tempfile::tempdir().unwrap();
        let unstored = directory.path().join(intake::UNSTORED_SPEECH);
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let (heard, moments) = mpsc::channel::<Moment>();
        let (post, voice_messages) = mpsc::channel();
        let text_channel = 100000000000000200;
        let script = [
            (false, 600),
            (true, 800),
            (false, 1200),
            (true, 800),
            (false, 1200),
        ];
        let samples: Vec<f32> = ticks(JP, 0, &script)
            .into_iter()
            .flat_map(|moment| match moment.heard.into_iter().next() {
                Some(Heard::Audio { samples, .. }) => {
                    samples.iter().map(|&s| s as f32 / 32768.0).collect()
                }
                _ => vec![0.0; TICK],
            })
            .collect();
        assert_eq!(cut(&samples).len(), 2, "two pieces");
        post.send(VoiceMessage {
            channel: text_channel,
            user: JP,
            start_ms: 1_790_000_000_000,
            attachment: triblespace::prelude::Id::new([7; 16]).unwrap(),
            samples,
        })
        .unwrap();
        let live = (
            heard.clone(),
            ticks(
                OTHER,
                1_790_000_001_000,
                &[(false, 600), (true, 800), (false, 1200)],
            ),
        );
        let hearing = std::thread::spawn(move || {
            let load = move || -> Result<Box<dyn Transcribe>> {
                Ok(Box::new(Interrupted {
                    words: std::cell::RefCell::new(
                        ["piece one", "in the call", "piece two"].into(),
                    ),
                    live: std::cell::RefCell::new(Some(live)),
                }))
            };
            hear(moments, Some(voice_messages), load, 7, &intake, &unstored);
        });
        let mut stored = Vec::new();
        while stored.len() < 2 {
            match queue.recv_timeout(std::time::Duration::from_secs(10)) {
                Ok(Work::Utterance(utterance)) => {
                    stored.push((utterance.channel, utterance.user, utterance.transcript))
                }
                Ok(_) => {}
                Err(error) => panic!("{error}: stored only {stored:?}"),
            }
        }
        drop(heard);
        hearing.join().unwrap();
        assert_eq!(
            stored,
            [
                (7, OTHER, "in the call".to_owned()),
                (text_channel, JP, "piece one piece two".to_owned()),
            ]
        );
    }

    /// What is heard goes to intake as utterances; with intake gone, and
    /// when it cannot be transcribed, it is kept; with no words, dropped.
    #[test]
    fn utterances_go_to_intake_or_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let unstored = directory.path().join(intake::UNSTORED_SPEECH);
        let (sender, queue) = std::sync::mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        let (heard, moments) = mpsc::channel();
        for moment in ticks(
            JP,
            1_790_000_000_000,
            &[(false, 600), (true, 800), (false, 1200)],
        ) {
            heard.send(moment).unwrap();
        }
        drop(heard);
        let load = || -> Result<Box<dyn Transcribe>> {
            Ok(Box::new(Fixed(std::cell::RefCell::new(vec![Ok(
                " hello there \n".to_owned(),
            )]))))
        };
        hear(moments, None, load, 7, &intake, &unstored);
        let Ok(Work::Utterance(utterance)) = queue.try_recv() else {
            panic!("the utterance goes to intake");
        };
        assert_eq!((utterance.channel, utterance.user), (7, JP));
        assert_eq!(utterance.transcript, "hello there");
        assert_eq!(&utterance.wav[..4], b"RIFF");
        assert!(!unstored.exists());

        let spoken = || Spoken {
            user: JP,
            start_ms: 5,
            samples: vec![0.25; 800],
        };
        let mut ear = Fixed(std::cell::RefCell::new(vec![
            Ok("  ".to_owned()),
            Err(anyhow::anyhow!("no")),
            Ok("kept".to_owned()),
        ]));
        store(&mut ear, spoken(), 7, &intake, &unstored);
        assert!(queue.try_recv().is_err(), "no words, nothing stored");
        assert!(!unstored.exists());
        store(&mut ear, spoken(), 7, &intake, &unstored);
        let name = format!("7-{JP}-5");
        let wav = std::fs::read(unstored.join(format!("{name}.wav"))).unwrap();
        assert_eq!(wav, wav_pcm16(&vec![0.25; 800]), "its audio is kept");
        drop((worker, queue));
        store(&mut ear, spoken(), 7, &intake, &unstored);
        assert_eq!(
            std::fs::read_to_string(unstored.join(format!("{name}.txt"))).unwrap(),
            "kept",
            "intake gone, the utterance is kept"
        );
    }

    #[test]
    fn hearing_reports_load_error_load_panic_ready_and_runtime_panic_to_media_health() {
        let dir = tempfile::tempdir().unwrap();
        let unstored = dir.path().join("unstored");
        let (sender, _queue) = std::sync::mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();

        // 1. Load error -> Failed
        let health = super::super::live::MediaHealth::new();
        let (_tx, rx) = mpsc::channel();
        hear_with_activity(
            rx,
            None,
            || Err(anyhow::anyhow!("CUDA_ERROR_OUT_OF_MEMORY")),
            7,
            &intake,
            &unstored,
            None,
            Some(&health),
        );
        assert!(
            matches!(
                health.snapshot().hearing,
                super::super::live::MediaWorkerState::Failed { ref error }
                    if error.contains("CUDA_ERROR_OUT_OF_MEMORY")
            ),
            "{:?}",
            health.snapshot()
        );

        // 2. Load panic -> Failed
        let health = super::super::live::MediaHealth::new();
        let (_tx, rx) = mpsc::channel();
        hear_with_activity(
            rx,
            None,
            || -> Result<Box<dyn Transcribe>> { panic!("voxtral load OOM panic") },
            7,
            &intake,
            &unstored,
            None,
            Some(&health),
        );
        assert!(
            matches!(
                health.snapshot().hearing,
                super::super::live::MediaWorkerState::Failed { ref error }
                    if error.contains("voxtral load OOM panic")
            ),
            "{:?}",
            health.snapshot()
        );

        // 3. Clean load + clean shutdown -> Ready preserved
        let health = super::super::live::MediaHealth::new();
        let (tx, rx) = mpsc::channel();
        drop(tx);
        hear_with_activity(
            rx,
            None,
            || Ok(Box::new(Fixed(std::cell::RefCell::new(Vec::new())))),
            7,
            &intake,
            &unstored,
            None,
            Some(&health),
        );
        assert!(
            matches!(
                health.snapshot().hearing,
                super::super::live::MediaWorkerState::Ready { detail: Some(_) }
            ),
            "{:?}",
            health.snapshot()
        );

        // 4. Runtime panic during transcription -> Failed
        struct PanickingEar;
        impl Transcribe for PanickingEar {
            fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
                panic!("runtime CUDA OOM panic");
            }
        }
        let health = super::super::live::MediaHealth::new();
        let (tx, rx) = mpsc::channel();
        for moment in ticks(JP, 1000, &[(false, 600), (true, 800), (false, 1200)]) {
            tx.send(moment).unwrap();
        }
        drop(tx);
        hear_with_activity(
            rx,
            None,
            || Ok(Box::new(PanickingEar)),
            7,
            &intake,
            &unstored,
            None,
            Some(&health),
        );
        assert!(
            matches!(
                health.snapshot().hearing,
                super::super::live::MediaWorkerState::Failed { ref error }
                    if error.contains("runtime CUDA OOM panic")
            ),
            "{:?}",
            health.snapshot()
        );
    }

    #[cfg(feature = "discord-hearing")]
    #[test]
    fn speaker_bank_loader_observes_live_enroll_and_retire_without_restart() {
        use mary::models::voxtral::voiceprint::VoiceprintAccumulator;
        use triblespace::core::id::genid;

        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("live-reload.pile");
        let key = dir.path().join("live-reload.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let storage = crate::storage::Storage::new(pile, Some(key));
        let voice = crate::voice::Voice::with_storage(storage.clone());
        let last_count = std::sync::Mutex::new(None);

        // 1. Before any enrollment: None (no speaker bank yet).
        assert!(voxtral::load_optional_speaker_bank(&storage, &last_count).is_none());

        // 2. Enroll one speaker live: immediately visible on the same Storage.
        let mut acc = VoiceprintAccumulator::new(4).unwrap();
        acc.observe(&[1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0], 2, None)
            .unwrap();
        let vp_bytes = acc.finish().unwrap().to_le_bytes();
        let person = *genid();
        voice
            .enroll_voiceprint(
                person,
                vp_bytes,
                0.35,
                crate::voice::VOICEPRINT_FORMAT_VP03,
            )
            .unwrap();
        let bank1 = voxtral::load_optional_speaker_bank(&storage, &last_count)
            .expect("live enrollment must appear without restart");
        assert_eq!(bank1.len(), 1);
        assert_eq!(*last_count.lock().unwrap(), Some(1));

        // 3. Retire speaker live: immediately returns None without restart.
        let retired = voice.retire_voiceprint(person).unwrap();
        assert!(retired.is_some());
        assert!(voxtral::load_optional_speaker_bank(&storage, &last_count).is_none());
        assert_eq!(*last_count.lock().unwrap(), Some(0));
    }

    #[test]
    fn hearing_propagates_speaker_attribution_and_fails_closed_on_piece_conflict() {
        use super::super::{SpeakerAttribution, UnknownSpeakerReason};
        let jp = triblespace::prelude::Id::new([0x41; 16]).unwrap();
        let fabio = triblespace::prelude::Id::new([0x42; 16]).unwrap();
        let jp_attr = SpeakerAttribution::Identified {
            person: jp,
            label: "JP".to_owned(),
            score: 0.23,
            margin: Some(0.09),
        };
        let fabio_attr = SpeakerAttribution::Identified {
            person: fabio,
            label: "Fabio".to_owned(),
            score: 0.20,
            margin: Some(0.06),
        };

        struct AttributedEar(SpeakerAttribution);
        struct AttributedSession {
            text: String,
            speaker: SpeakerAttribution,
        }
        impl Transcribe for AttributedEar {
            fn listen(&self) -> Result<Box<dyn Transcription + '_>> {
                Ok(Box::new(AttributedSession {
                    text: String::new(),
                    speaker: self.0.clone(),
                }))
            }
        }
        impl Transcription for AttributedSession {
            fn push(&mut self, samples: &[f32]) -> Result<()> {
                if !samples.is_empty() && self.text.is_empty() {
                    self.text = "First sentence. Second".to_owned();
                }
                Ok(())
            }
            fn finish(self: Box<Self>) -> Result<String> {
                Ok(format!("{} sentence.", self.text))
            }
            fn heard(&self) -> &str {
                &self.text
            }
            fn speaker(&self) -> Option<SpeakerAttribution> {
                Some(self.speaker.clone())
            }
        }

        let ear = AttributedEar(jp_attr.clone());
        let mut active = None;
        let mut listener = Listener::default();
        let directory = tempfile::tempdir().unwrap();
        let (sender, queue) = mpsc::channel();
        let worker = intake::Worker::from_sender(sender);
        let intake = worker.inbox().unwrap();
        for moment in ticks(JP, 0, &[(false, 600), (true, 800), (false, 1200)]) {
            hear_moment(
                &ear,
                &mut active,
                &mut listener,
                moment,
                7,
                &intake,
                directory.path(),
            );
        }
        let mut saw_sentence = false;
        let mut saw_utterance = false;
        while let Ok(work) = queue.try_recv() {
            match work {
                Work::Sentence(s) => {
                    assert_eq!(s.speaker, Some(jp_attr.clone()));
                    saw_sentence = true;
                }
                Work::Utterance(u) => {
                    assert_eq!(u.speaker, Some(jp_attr.clone()));
                    saw_utterance = true;
                }
                _ => {}
            }
        }
        assert!(saw_sentence, "mid-utterance sentence should carry speaker");
        assert!(saw_utterance, "final utterance should carry speaker");

        // Multi-piece voice messages fail closed when pieces disagree on person.
        assert_eq!(
            combine_piece_attributions(&[jp_attr.clone(), jp_attr.clone()]),
            Some(jp_attr.clone())
        );
        assert!(matches!(
            combine_piece_attributions(&[jp_attr, fabio_attr]),
            Some(SpeakerAttribution::Unknown {
                reason: UnknownSpeakerReason::Conflicting,
                ..
            })
        ));
    }
}
