//! The voice connection of `discord live`: the bot in a voice channel,
//! hanging off the process's one gateway session and speaking with one
//! resident Qwen3-TTS synthesizer from `voice`.
//!
//! The bot asks the gateway session ([`super::gateway`]) to join the voice
//! channel, and the session id, voice token and voice endpoint Discord replies
//! with go to songbird's voice driver, which does the rest (UDP, Opus, and
//! the DAVE end-to-end encryption Discord requires of every voice connection
//! since 2026-03-02). Being in the channel is a goal, not a single request:
//! the join is asked for again after a new session, when the bot is taken out
//! of the channel, when the driver loses its connection and does not get it
//! back once handed it again, and whenever a join is not confirmed by a
//! working voice connection. When the details the driver connects with stop
//! working while the bot is still in the channel, the bot leaves the channel
//! and joins it again, for new ones. No serenity: nothing here needs a cache,
//! commands or events beyond those.
//!
//! `discord say` publishes a say request into the discord collection; the
//! speaker plays the requests for its voice channel oldest first
//! ([`super::say`]) and records what became of each as an outcome on it:
//! started when it takes one, then played once the playback track
//! completed (evidence that it played, never that anyone heard it), or
//! failed with the reason. A request is therefore played at most once
//! across restarts, and any process that can write the collection can ask
//! for speech. A line is spoken sentence by sentence, and each sentence
//! plays while it is synthesized, from its first decoded hop of audio on.
//! Speaking runs beside the gateway, never in its way: a voice server
//! update is handled while a line plays. A line during which the voice connection was
//! lost in any way that was observed (the bot leaving the channel, the voice
//! server going away, the driver disconnecting, whether asked to or not, or
//! re-establishing its connection, a new connection replacing a working one)
//! is played again by the same process; a drop nobody has noticed yet when
//! the line ends is not.
//! A synthesizer that breaks (a panic in synthesis), or lines failing
//! several times in a row, end the process, so that its supervisor starts it
//! again with a fresh model.
//!
//! With the `discord-hearing` feature and `--hear`, the bot also hears
//! everybody else in the channel ([`super::hearing`]): songbird then decodes
//! what it receives to 16 kHz mono, and what each says is stored as a message
//! in the voice channel through intake.
//!
//! Built with the `discord-voice` feature.

use super::gateway;
use super::intake::Inbox;
use super::live::Beside;
use super::say::SayQueue;
use crate::discord::{PendingSay, SayOutcome};
use crate::voice::options::SpeechOptions;
use crate::voice::synthesis::{prebuffer_target_secs, ModelSources, Synthesizer};
use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use songbird::id::{ChannelId, GuildId, UserId};
use songbird::input::RawAdapter;
use songbird::tracks::PlayMode;
use songbird::{ConnectionInfo, CoreEvent, Driver};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::time::Instant;

/// How often the speaker looks at the store for new say requests.
const QUEUE_POLL: Duration = Duration::from_millis(250);
/// How long a join may go unconfirmed by a voice connection before it is
/// asked for again.
const JOIN_CONFIRM: Duration = Duration::from_secs(20);
/// Lines in a row that could not be spoken after which the process ends, so
/// that it starts again with a fresh model and voice driver.
const FAILED_IN_A_ROW: u32 = 3;
/// The longest piece of a line the synthesizer is given at once, about thirty
/// seconds of speech ([`pieces`]). A line up to this long is one generation,
/// so its cadence runs across its sentences; a longer one is cut between
/// sentences, never inside one.
const MAX_PIECE_CHARS: usize = 400;
/// A measured synthesis rate (seconds of audio per second) at or above which
/// a sentence starts playing on its first hop. Breeze in four-bit runs at about
/// 2; below this the prebuffer keeps its margin, e.g. when hearing shares the GPU.
const FAST_ENOUGH_RATE: f64 = 1.5;
/// The synthesizer's PCM: 24 kHz mono.
const SAMPLE_RATE: u32 = mary::speak::SpeakStream::SAMPLE_RATE;

/// What the synthesizer is asked to speak: a say request's words and
/// delivery, or a piece of them.
#[derive(Clone, Debug, PartialEq)]
struct QueuedSpeech {
    text: String,
    options: SpeechOptions,
}

impl QueuedSpeech {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.text.trim().is_empty(),
            "a line to say must not be empty"
        );
        self.options.validate()
    }

    fn pieces(&self) -> Vec<Self> {
        pieces(&self.text)
            .into_iter()
            .map(|text| Self {
                text,
                options: self.options.clone(),
            })
            .collect()
    }
}

impl From<String> for QueuedSpeech {
    fn from(text: String) -> Self {
        Self {
            text,
            options: SpeechOptions::default(),
        }
    }
}
impl From<&str> for QueuedSpeech {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

/// Which voice channel to join, whose say requests are played there, and
/// who is told once the voice connection is up.
pub struct Config {
    pub guild: NonZeroU64,
    pub channel: NonZeroU64,
    /// A text channel the greeting is posted in once the voice connection is
    /// up, so that people know to join.
    pub announce: Option<NonZeroU64>,
    pub greeting: String,
    /// The say requests of the voice channel, read from the discord
    /// collection.
    pub requests: SayQueue,
    /// Speech backend sources (captured up front without touching `std::env`
    /// inside the voice task; shares the host's open `Storage` when present).
    pub sources: ModelSources,
    /// What the channel is heard with; nobody is heard without it.
    #[cfg(feature = "discord-hearing")]
    pub hearing: Option<super::hearing::Config>,
    /// Optional shared voice activity signal for co-resident background GPU workers.
    pub activity: Option<Arc<super::live::VoiceActivity>>,
    /// Optional shared speech/hearing worker health signal for embedding hosts.
    pub media_health: Option<Arc<super::live::MediaHealth>>,
}

/// Start the voice connection's task beside the gateway session, which
/// `commands` reaches and whose every dispatch the task is handed. It runs
/// until the speech model cannot load or breaks, or until the dispatches stop
/// coming, and leaves the channel either way. Nothing else ends it: gateway
/// reconnects, lost voice connections and a line that could not be spoken
/// are all recovered from while the speech model stays loaded.
///
/// `intake` is where what is heard is stored, with hearing configured;
/// hearing is off without it.
pub fn start(
    config: Config,
    token: String,
    commands: mpsc::UnboundedSender<Value>,
    intake: Option<Inbox>,
) -> Beside {
    let (dispatches, inbox) = mpsc::unbounded_channel();
    Beside {
        dispatches,
        task: tokio::spawn(run(config, token, inbox, commands, intake)),
    }
}

async fn run(
    config: Config,
    token: String,
    mut dispatches: mpsc::UnboundedReceiver<Value>,
    commands: mpsc::UnboundedSender<Value>,
    intake: Option<Inbox>,
) -> Result<()> {
    let Config {
        guild,
        channel,
        announce,
        greeting,
        requests,
        sources,
        #[cfg(feature = "discord-hearing")]
        hearing,
        activity,
        media_health,
    } = config;
    if let Some(health) = &media_health {
        health.set_speech(super::live::MediaWorkerState::Loading);
    }
    #[cfg(feature = "discord-hearing")]
    let driver = voice_driver(channel, hearing, intake, media_health.as_deref());
    #[cfg(not(feature = "discord-hearing"))]
    let driver = voice_driver(channel, intake, media_health.as_deref());
    let driver = Arc::new(Mutex::new(driver));
    let (lost, mut losses) = mpsc::unbounded_channel();
    let interruptions = Arc::new(AtomicU64::new(0));
    let events = VoiceEvents {
        lost,
        interruptions: interruptions.clone(),
    };
    for event in [CoreEvent::DriverDisconnect, CoreEvent::DriverReconnect] {
        driver
            .lock()
            .await
            .add_global_event(songbird::Event::Core(event), events.clone());
    }
    let (connected, is_connected) = watch::channel(false);
    let mut link = Link::new(connected, interruptions.clone());
    let greet = announce.map(|channel| (token, channel, greeting));
    let mut speaker = tokio::spawn(speak_queue(
        SpeechWorker::start(sources),
        requests,
        Voice {
            driver: driver.clone(),
            connected: is_connected,
            interruptions,
        },
        greet,
        activity,
        media_health,
    ));

    let mut voice = VoiceJoin::new(guild, channel);
    let (connects, mut connected_results) = mpsc::unbounded_channel();
    // Hand the driver a connection as a numbered attempt, whose result comes
    // back beside the task.
    let hand = |(attempt, info): (u64, ConnectionInfo)| {
        let driver = driver.clone();
        let connects = connects.clone();
        async move {
            let pending = driver.lock().await.connect(info);
            tokio::spawn(async move {
                let _ = connects.send((attempt, pending.await.map_err(|error| error.to_string())));
            });
        }
    };
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    let outcome = loop {
        tokio::select! {
            spoke = &mut speaker => {
                break match spoke {
                    Ok(Ok(())) => Err(anyhow!("the speaker stopped")),
                    Ok(Err(error)) => Err(error),
                    Err(error) => Err(anyhow!("the speaker task stopped: {error}")),
                };
            }
            dispatch = dispatches.recv() => {
                // The process is stopping.
                let Some(dispatch) = dispatch else {
                    break Ok(());
                };
                match dispatch["t"].as_str() {
                    // A new session: join at once. Its voice state is new too.
                    Some("READY") => link.join.now(Instant::now()),
                    // A resumed one keeps its voice state; join only if the
                    // bot is out of the channel.
                    Some("RESUMED") if !link.connected() => link.join.soon(Instant::now()),
                    _ => {}
                }
                match voice.observe(&dispatch) {
                    Some(VoiceChange::Connect(info)) => {
                        eprintln!(
                            "[discord] joining voice channel {channel} in guild {guild} as user {:?}",
                            info.user_id
                        );
                        hand(link.connect(info)).await;
                    }
                    Some(VoiceChange::Left) => {
                        eprintln!("[discord] the bot is out of voice channel {channel}; joining again");
                        link.left(Instant::now());
                    }
                    Some(VoiceChange::ServerGone) => {
                        eprintln!(
                            "[discord] the voice server went away; waiting for Discord to allocate another"
                        );
                        link.server_gone(Instant::now());
                        driver.lock().await.leave();
                    }
                    None => {}
                }
            }
            Some((this, result)) = connected_results.recv() => {
                match (link.result(this, result.is_ok(), Instant::now()), result) {
                    (false, _) => {}
                    (true, Ok(())) => eprintln!("[discord] voice connected"),
                    (true, Err(error)) => {
                        eprintln!("[discord] connecting the voice driver failed: {error}");
                    }
                }
            }
            Some((reason, gone)) = losses.recv() => {
                eprintln!("[discord] the voice connection dropped ({reason})");
                let again = if gone {
                    link.invalid(Instant::now())
                } else {
                    link.lost(Instant::now())
                };
                if let Some(again) = again {
                    hand(again).await;
                }
            }
            _ = ticker.tick() => {
                if link.leave(Instant::now()) {
                    eprintln!(
                        "[discord] the voice connection is stale; leaving voice channel {channel} \
                         to join it again with a new voice session"
                    );
                    let _ = commands.send(gateway::voice_state(guild, None));
                    continue;
                }
                let (join, again) = link.tick(Instant::now());
                if join {
                    let _ = commands.send(gateway::voice_state(guild, Some(channel)));
                }
                if let Some(again) = again {
                    hand(again).await;
                }
            }
        }
    };
    speaker.abort();
    driver.lock().await.leave();
    // Leave the channel on the gateway too, so the bot does not linger in it.
    let _ = commands.send(gateway::voice_state(guild, None));
    outcome
}

/// The voice driver, hearing the channel when hearing is configured and
/// intake is there to store what it hears.
fn voice_driver(
    channel: NonZeroU64,
    #[cfg(feature = "discord-hearing")] hearing: Option<super::hearing::Config>,
    intake: Option<Inbox>,
    media_health: Option<&super::live::MediaHealth>,
) -> Driver {
    #[cfg(feature = "discord-hearing")]
    if let Some(hearing) = hearing {
        if let Some(health) = media_health {
            health.set_hearing(super::live::MediaWorkerState::Loading);
        }
        let Some(intake) = intake else {
            let reason = "hearing is off: there is no intake to store what is heard";
            eprintln!("[discord] {reason}");
            if let Some(health) = media_health {
                health.set_hearing(super::live::MediaWorkerState::Failed {
                    error: reason.to_owned(),
                });
            }
            return Driver::new(songbird::Config::default());
        };
        let mut driver =
            Driver::new(songbird::Config::default().decode_mode(super::hearing::decode_mode()));
        match super::hearing::start(hearing, channel.get(), intake, &mut driver) {
            Ok(()) => eprintln!("[discord] hearing voice channel {channel}"),
            Err(error) => {
                eprintln!("[discord] hearing is off: {error:#}");
                if let Some(health) = media_health {
                    health.set_hearing(super::live::MediaWorkerState::Failed {
                        error: format!("{error:#}"),
                    });
                }
            }
        }
        return driver;
    }
    let _ = (channel, intake, media_health);
    Driver::new(songbird::Config::default())
}

/// The voice connection as the task keeps it: whether one works (what the
/// speaker waits on), when to ask to join again, and the connection the
/// driver was last handed, while its voice session and server stand.
///
/// Whether a connection works is the driver's answer to the newest
/// connection attempt, never the order in which answers and losses reach the
/// task: those come on separate channels, and a loss the driver reported
/// before it took up an attempt can reach the task after that attempt began,
/// or after its answer. A loss therefore outdates every attempt in flight and
/// hands the driver the last connection again, as a new attempt: at once, or
/// with the next join while the backoff runs. The driver takes its requests
/// in order, so that attempt is answered after whatever the loss was about:
/// at once when the driver holds a working connection with that very
/// information (a loss of an older connection), by reconnecting otherwise.
/// A join the gateway is asked for again hands the driver the last
/// connection again too, as songbird's own `Call` does for the channel it is
/// in, since Discord need not answer a join to the channel the bot is
/// already in. That holds only while the connection can still work. One
/// that failed two attempts in a row, or was lost because Discord no longer
/// knows its voice session or server, is stale: handed again, it would be
/// dialled for as long as Discord keeps the bot in the channel (for four
/// hours on 2026-10-29, every attempt failing to resolve the host of an
/// endpoint that no longer existed). A stale connection is dropped, and each
/// join until a new connection comes leaves the channel first, so that
/// Discord ends the voice session and answers the join with a new session
/// and server. The bot leaving the channel or the voice server going away
/// ends a connection too: nothing is handed again until a new one comes.
/// songbird 0.6.0 cannot call off a reconnect it has under way when the
/// driver is told to leave; a connection it makes to a server that went away
/// is not counted as working, and the new server's connection replaces it.
///
/// Every loss the task observes is counted in `interruptions`, which the
/// driver's own disconnects and reconnects count too, before the connection
/// is marked down: a line whose end the speaker hears at the moment of a loss
/// still sees the loss, and so does one whose connection was lost and made
/// again before the speaker looked, which `connected` alone would show as
/// never down.
struct Link {
    connected: watch::Sender<bool>,
    interruptions: Arc<AtomicU64>,
    join: Rejoin,
    attempt: u64,
    /// The connection the driver was last handed, while it stands.
    info: Option<ConnectionInfo>,
    /// The voice server went away and no new one has come: losses the driver
    /// reports meanwhile are of the server that went away, and do not bring
    /// the join forward.
    reallocating: bool,
    /// The last connection failed its newest attempt: one more failure in
    /// a row and it is stale.
    failed: bool,
    /// The last connection went stale and no new one has come, while the
    /// bot is in the channel as far as Discord is concerned: each join
    /// leaves the channel first.
    rejoining: bool,
    /// A rejoin's leave went out and its join has not yet.
    leaving: bool,
}

impl Link {
    fn new(connected: watch::Sender<bool>, interruptions: Arc<AtomicU64>) -> Self {
        Self {
            connected,
            interruptions,
            join: Rejoin::default(),
            attempt: 0,
            info: None,
            reallocating: false,
            failed: false,
            rejoining: false,
            leaving: false,
        }
    }

    fn connected(&self) -> bool {
        *self.connected.borrow()
    }

    /// The voice connection does not work: counted as a loss first, then
    /// marked down.
    fn down(&mut self) {
        self.interruptions.fetch_add(1, Ordering::SeqCst);
        self.connected.send_replace(false);
    }

    /// A new connection, as the attempt to hand the driver. One that works
    /// is replaced by it, and lost to a line playing on it.
    fn connect(&mut self, info: ConnectionInfo) -> (u64, ConnectionInfo) {
        if self.connected() {
            self.down();
        }
        self.reallocating = false;
        self.failed = false;
        self.rejoining = false;
        self.leaving = false;
        self.info = Some(info.clone());
        self.attempt += 1;
        (self.attempt, info)
    }

    /// The last connection again, as a new attempt, while there is one.
    fn again(&mut self) -> Option<(u64, ConnectionInfo)> {
        let info = self.info.clone()?;
        self.attempt += 1;
        Some((self.attempt, info))
    }

    /// The driver lost a connection, which one it does not say. Every
    /// attempt in flight is outdated, and the last connection is handed to
    /// the driver again: at once while the backoff allows (see
    /// [`Rejoin::lost`]), else with the next join. With none to hand it, the
    /// gateway is asked soon, unless a new voice server is awaited anyway.
    fn lost(&mut self, now: Instant) -> Option<(u64, ConnectionInfo)> {
        self.down();
        self.attempt += 1;
        if self.info.is_none() {
            if !self.reallocating {
                self.join.soon(now);
            }
            return None;
        }
        if self.join.lost(now) {
            self.again()
        } else {
            None
        }
    }

    /// The bot is out of the channel: its connection is over, and a join is
    /// asked for soon. During a rejoin (most often, this is the answer to its
    /// leave) a join is due already, and it no longer needs to leave first.
    fn left(&mut self, now: Instant) {
        self.over();
        self.reallocating = false;
        self.leaving = false;
        if !std::mem::take(&mut self.rejoining) {
            self.join.soon(now);
        }
    }

    /// The driver lost its connection because Discord no longer knows its
    /// voice session or server (see [`session_gone`]): a loss, after which
    /// the connection is stale on its first failure. Handed again at once,
    /// it is answered at once if what was lost is an older connection the
    /// driver was still reconnecting to (see [`Link::lost`]), and fails
    /// otherwise; with the backoff running, it is stale at once.
    fn invalid(&mut self, now: Instant) -> Option<(u64, ConnectionInfo)> {
        let again = self.lost(now);
        if again.is_some() {
            self.failed = true;
        } else if self.info.is_some() {
            self.stale(now);
        }
        again
    }

    /// The last connection is stale: it is never handed again, every
    /// attempt in flight is outdated, and after the current backoff the
    /// channel is left and joined again.
    fn stale(&mut self, now: Instant) {
        self.info = None;
        self.failed = false;
        self.attempt += 1;
        self.rejoining = true;
        self.join.soon(now);
    }

    /// The voice server went away: its connection is over, and Discord
    /// allocates another.
    fn server_gone(&mut self, now: Instant) {
        self.over();
        self.reallocating = true;
        self.join.reallocating(now);
    }

    /// The connection is over, and so is every attempt in flight.
    fn over(&mut self) {
        self.info = None;
        self.attempt += 1;
        self.down();
    }

    /// A connection attempt's result, which counts (the return) only for the
    /// newest attempt. A connection whose second attempt in a row failed is
    /// stale.
    fn result(&mut self, attempt: u64, connected: bool, now: Instant) -> bool {
        if attempt != self.attempt {
            return false;
        }
        if connected {
            self.failed = false;
            self.connected.send_replace(true);
            self.join.confirmed(now);
        } else {
            self.down();
            if std::mem::replace(&mut self.failed, true) {
                self.stale(now);
            } else {
                self.join.soon(now);
            }
        }
        true
    }

    /// Whether to ask the gateway to leave the channel now: a rejoin's join
    /// is due, and its leave has not gone out. The join follows with a later
    /// tick, not with the leave: the gateway sends only the newest of the
    /// voice state updates it holds at once.
    fn leave(&mut self, now: Instant) -> bool {
        if !self.rejoining || self.leaving || self.join.due.is_none_or(|due| now < due) {
            return false;
        }
        self.leaving = true;
        true
    }

    /// Whether to ask the gateway to join now, and the last connection to
    /// hand the driver again with it, while there is one. During a rejoin,
    /// a join goes out only after its leave.
    fn tick(&mut self, now: Instant) -> (bool, Option<(u64, ConnectionInfo)>) {
        if self.rejoining && !self.leaving {
            return (false, None);
        }
        if !self.join.take(now, self.connected()) {
            return (false, None);
        }
        self.leaving = false;
        (true, self.again())
    }
}

/// When to ask the gateway to join the voice channel: at once for a new
/// session, soon after the bot lost the channel, and again while a join is
/// not confirmed by a working voice connection, backing off from five
/// seconds to a minute. Only a connection that lasted [`JOIN_CONFIRM`] resets
/// the backoff: one lost soon after it connected (another process on the
/// same bot token taking the channel, a voice server refusing the connection
/// after its handshake) counts as one more attempt that did not work.
#[derive(Debug, Default)]
struct Rejoin {
    due: Option<Instant>,
    attempts: u32,
    /// Since when the current voice connection works.
    up_since: Option<Instant>,
}

impl Rejoin {
    /// A new session: join now, as a first attempt.
    fn now(&mut self, now: Instant) {
        self.due = Some(now);
        self.attempts = 0;
    }

    /// The bot is out of the channel: join after the current backoff, or
    /// sooner if a join was already due.
    fn soon(&mut self, now: Instant) {
        self.ended(now);
        self.by(now + Self::wait(self.attempts));
    }

    /// The driver lost its connection: whether to hand it the connection
    /// again at once, which counts as an attempt. Only a first attempt goes
    /// at once, the gateway asked only if the driver has not reconnected by
    /// [`JOIN_CONFIRM`]; after an attempt that did not work the connection
    /// is handed again with the next join, after the current backoff, so a
    /// voice server that drops every connection right after its handshake
    /// is not reconnected to in a loop.
    fn lost(&mut self, now: Instant) -> bool {
        self.ended(now);
        if self.attempts == 0 {
            self.attempts = 1;
            self.by(now + JOIN_CONFIRM);
            return true;
        }
        self.by(now + Self::wait(self.attempts));
        false
    }

    /// The voice server went away, and Discord allocates another, which
    /// comes as a new voice server update: ask to join again only if none has
    /// come by [`JOIN_CONFIRM`] (or the current backoff, when longer).
    fn reallocating(&mut self, now: Instant) {
        self.ended(now);
        self.due = Some(now + JOIN_CONFIRM.max(Self::wait(self.attempts)));
    }

    /// A join is due by `at` at the latest.
    fn by(&mut self, at: Instant) {
        self.due = Some(self.due.map_or(at, |due| due.min(at)));
    }

    /// The voice connection ended: one that lasted resets the backoff.
    fn ended(&mut self, now: Instant) {
        let lasted = self
            .up_since
            .take()
            .is_some_and(|since| now.saturating_duration_since(since) >= JOIN_CONFIRM);
        if lasted {
            self.attempts = 0;
        }
    }

    /// A voice connection works, as of `now`: nothing is due.
    fn confirmed(&mut self, now: Instant) {
        self.due = None;
        self.up_since.get_or_insert(now);
    }

    /// Whether a join is due now; if so, the next one is scheduled in case
    /// this one goes unconfirmed. A join that went out while the voice
    /// connection works (`connected`) is confirmed by that connection:
    /// Discord need not answer a join to the channel the bot is already in.
    fn take(&mut self, now: Instant, connected: bool) -> bool {
        if self.due.is_none_or(|due| now < due) {
            return false;
        }
        if connected && self.attempts > 0 {
            self.confirmed(now);
            return false;
        }
        self.attempts = self.attempts.saturating_add(1);
        self.due = Some(now + JOIN_CONFIRM.max(Self::wait(self.attempts)));
        true
    }

    fn wait(attempts: u32) -> Duration {
        match attempts {
            0 => Duration::ZERO,
            n => Duration::from_secs(5 << (n - 1).min(4)).min(Duration::from_secs(60)),
        }
    }
}

/// What a dispatch means for the voice connection.
#[derive(Debug)]
enum VoiceChange {
    /// Everything the driver needs to connect.
    Connect(ConnectionInfo),
    /// The bot's own voice state says it is not in the channel.
    Left,
    /// The voice server went away (an update without an endpoint): the
    /// connection to it is over, and a new server update will follow.
    ServerGone,
}

/// What songbird's driver needs to connect, gathered from the gateway's
/// dispatches: the bot's user (READY), its voice session (its own
/// VOICE_STATE_UPDATE) and a voice server (VOICE_SERVER_UPDATE), which may
/// arrive in either order. Every new voice server, from the first join, a
/// re-join, or Discord moving the voice server, yields one connection once
/// the session it belongs to is known. A voice server update without an
/// endpoint takes the server away, one not yet handed to the driver
/// included, until a new one comes.
struct VoiceJoin {
    guild: NonZeroU64,
    channel: NonZeroU64,
    user: Option<u64>,
    session_id: Option<String>,
    /// A voice server, as (token, endpoint), not yet handed to the driver.
    server: Option<(String, String)>,
}

impl VoiceJoin {
    fn new(guild: NonZeroU64, channel: NonZeroU64) -> Self {
        Self {
            guild,
            channel,
            user: None,
            session_id: None,
            server: None,
        }
    }

    fn observe(&mut self, dispatch: &Value) -> Option<VoiceChange> {
        let d = &dispatch["d"];
        match dispatch["t"].as_str() {
            Some("READY") => {
                // A new gateway session: the last one's voice state is gone.
                self.user = snowflake(&d["user"]["id"]);
                self.session_id = None;
                self.server = None;
            }
            Some("VOICE_STATE_UPDATE")
                if self.user.is_some()
                    && snowflake(&d["user_id"]) == self.user
                    && snowflake(&d["guild_id"]) == Some(self.guild.get()) =>
            {
                if snowflake(&d["channel_id"]) != Some(self.channel.get()) {
                    // The end of an older voice session, such as the last
                    // gateway session's, is not this one's.
                    let current = self.session_id.as_deref();
                    if current.is_some() && d["session_id"].as_str() != current {
                        return None;
                    }
                    // Disconnected, or moved elsewhere: this voice session
                    // is over, and so is any server it was given.
                    self.session_id = None;
                    self.server = None;
                    return Some(VoiceChange::Left);
                }
                self.session_id = d["session_id"].as_str().map(str::to_owned);
            }
            Some("VOICE_SERVER_UPDATE") if snowflake(&d["guild_id"]) == Some(self.guild.get()) => {
                // A null endpoint means the voice server went away and
                // another is being allocated: disconnect, and connect to
                // nothing until an update with an endpoint follows.
                let (Some(token), Some(endpoint)) = (d["token"].as_str(), d["endpoint"].as_str())
                else {
                    self.server = None;
                    return Some(VoiceChange::ServerGone);
                };
                self.server = Some((token.to_owned(), endpoint.to_owned()));
            }
            _ => return None,
        }
        let user = NonZeroU64::new(self.user?)?;
        let session_id = self.session_id.clone()?;
        let (token, endpoint) = self.server.take()?;
        Some(VoiceChange::Connect(ConnectionInfo {
            channel_id: ChannelId(self.channel),
            endpoint,
            guild_id: GuildId(self.guild),
            session_id,
            token,
            user_id: UserId(user),
        }))
    }
}

/// What the driver does to the voice connection: each reconnect and each
/// disconnect is counted, one the task asked for (leaving a voice server that
/// went away) included, since a line playing across one may not have been
/// heard, and a connection it lost is reported to the voice task.
#[derive(Clone)]
struct VoiceEvents {
    /// Each loss: what the driver said, and whether Discord no longer knows
    /// the connection's voice session or server.
    lost: mpsc::UnboundedSender<(String, bool)>,
    interruptions: Arc<AtomicU64>,
}

#[async_trait::async_trait]
impl songbird::EventHandler for VoiceEvents {
    async fn act(&self, context: &songbird::EventContext<'_>) -> Option<songbird::Event> {
        match context {
            songbird::EventContext::DriverReconnect(_) => {
                eprintln!("[discord] the voice driver reconnected on its own");
                self.interruptions.fetch_add(1, Ordering::SeqCst);
            }
            songbird::EventContext::DriverDisconnect(data) => {
                self.interruptions.fetch_add(1, Ordering::SeqCst);
                let requested = matches!(
                    data.reason,
                    Some(songbird::events::context_data::DisconnectReason::Requested)
                );
                if is_loss(data.kind, requested) {
                    let _ = self.lost.send((
                        format!("{:?}: {:?}", data.kind, data.reason),
                        session_gone(data.reason),
                    ));
                }
            }
            _ => {}
        }
        None
    }
}

/// Whether a driver disconnect is the loss of a connection that worked:
/// one the task did not ask for, of a connection songbird had made. A
/// connection attempt that gave up is reported by the attempt's own result,
/// and handing it again on its failure would retry it forever.
fn is_loss(kind: songbird::events::context_data::DisconnectKind, requested: bool) -> bool {
    !requested && kind != songbird::events::context_data::DisconnectKind::Connect
}

/// Whether a driver disconnect says that Discord no longer knows the voice
/// session (close code 4006) or the voice server (4011) the connection was
/// made with: connecting with the same details cannot work again, and the
/// bot, in the channel as far as Discord is concerned, needs a new voice
/// session and server. A voice server that crashed (4015) or a session that
/// timed out (4009) can be resumed, and are ordinary losses.
fn session_gone(reason: Option<songbird::events::context_data::DisconnectReason>) -> bool {
    use songbird::events::context_data::DisconnectReason;
    use songbird::model::CloseCode;
    matches!(
        reason,
        Some(DisconnectReason::WsClosed(Some(
            CloseCode::SessionInvalid | CloseCode::ServerNotFound
        )))
    )
}

/// What the speaker needs of the voice connection: the driver, whether it
/// works, and how often it was lost or re-established, as the task and the
/// driver observed.
struct Voice {
    driver: Arc<Mutex<Driver>>,
    connected: watch::Receiver<bool>,
    interruptions: Arc<AtomicU64>,
}

/// Play the voice channel's say requests, one at a time, whenever the voice
/// connection works: the greeting first, once. Fails when the speech model
/// cannot load or breaks, when [`FAILED_IN_A_ROW`] requests in a row could
/// not be played, or when an outcome cannot be recorded (a request whose
/// outcome cannot be written would be played again and again).
async fn speak_queue(
    speech: SpeechWorker,
    requests: SayQueue,
    voice: Voice,
    greet: Option<(String, NonZeroU64, String)>,
    activity: Option<Arc<super::live::VoiceActivity>>,
    media_health: Option<Arc<super::live::MediaHealth>>,
) -> Result<()> {
    let result = speak_queue_inner(speech, requests, voice, greet, activity, media_health.as_deref()).await;
    if let Err(ref error) = result {
        if let Some(health) = &media_health {
            health.set_speech(super::live::MediaWorkerState::Failed {
                error: format!("{error:#}"),
            });
        }
    }
    result
}

async fn speak_queue_inner(
    speech: SpeechWorker,
    mut requests: SayQueue,
    mut voice: Voice,
    greet: Option<(String, NonZeroU64, String)>,
    activity: Option<Arc<super::live::VoiceActivity>>,
    media_health: Option<&super::live::MediaHealth>,
) -> Result<()> {
    speech.ready().await?;
    if let Some(health) = media_health {
        health.set_speech(super::live::MediaWorkerState::Ready { detail: None });
    }
    eprintln!("[discord] speech ready");
    let mut greet = greet;
    let mut failed_in_a_row = 0;
    // The request being played; kept across an interruption, which plays it
    // again without looking at the store.
    let mut current: Option<PendingSay> = None;
    loop {
        if voice.connected.wait_for(|up| *up).await.is_err() {
            return Ok(());
        }
        if let Some((token, channel, greeting)) = greet.take() {
            if let Err(error) = announce(token, channel, greeting).await {
                eprintln!("[discord] the greeting was not posted: {error:#}");
            }
        }
        if current.is_none() {
            let mut queue = requests.clone();
            let (queue, next) = blocking(move || {
                let next = queue.next();
                Ok((queue, next))
            })
            .await?;
            requests = queue;
            current = next.unwrap_or_else(|error| {
                eprintln!("[discord] reading the say requests failed: {error:#}");
                None
            });
        }
        let Some(say) = current.clone() else {
            tokio::time::sleep(QUEUE_POLL).await;
            continue;
        };
        let request = say.request;
        // Started is recorded beside the synthesis, so that the first sound
        // does not wait for a commit.
        let recorder = requests.clone();
        let started =
            tokio::task::spawn_blocking(move || recorder.record(request, SayOutcome::Started));
        let line = QueuedSpeech {
            text: say.text,
            options: say.options,
        };
        let spoken = {
            let _busy = activity
                .as_deref()
                .map(super::live::VoiceActivity::begin_gpu_work);
            speak_line(&mut voice, &speech, &line).await
        };
        match started.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!(
                "[discord] say request {request:X} was not recorded as started: {error:#}"
            ),
            Err(error) => {
                eprintln!("[discord] recording say request {request:X} as started stopped: {error}")
            }
        }
        let reason = match spoken {
            Spoken::Played => {
                failed_in_a_row = 0;
                None
            }
            Spoken::Failed(error) => {
                eprintln!("[discord] say request {request:X} failed: {error:#}");
                failed_in_a_row += 1;
                Some(format!("{error:#}"))
            }
            Spoken::Broken(error) => {
                // Settled first: if this request is what broke the
                // synthesizer, the next process must not meet it again.
                let reason = format!("the synthesizer broke: {error:#}");
                let recorder = requests.clone();
                if let Err(record) =
                    blocking(move || recorder.record(request, SayOutcome::Failed(&reason))).await
                {
                    eprintln!(
                        "[discord] say request {request:X} was not recorded as failed: {record:#}"
                    );
                }
                return Err(error.context("the synthesizer broke"));
            }
            Spoken::Interrupted => {
                eprintln!(
                    "[discord] the voice connection dropped or was re-established mid-line; \
                     it is played again once it works"
                );
                continue;
            }
        };
        let recorder = requests.clone();
        blocking(move || {
            recorder.record(
                request,
                reason
                    .as_deref()
                    .map_or(SayOutcome::Played, SayOutcome::Failed),
            )
        })
        .await
        .context("record how a say request went")?;
        current = None;
        if failed_in_a_row >= FAILED_IN_A_ROW {
            return Err(anyhow!(
                "{failed_in_a_row} say requests in a row could not be played"
            ));
        }
    }
}

/// Run `operation` off the async workers: the store blocks.
async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| anyhow!("a store task stopped: {error}"))?
}

/// How one line went.
enum Spoken {
    /// Its playback track completed: it played, which is no evidence that
    /// anyone heard it.
    Played,
    /// It cannot be spoken: unreadable, unsynthesizable, or the track failed.
    Failed(anyhow::Error),
    /// The synthesizer is gone; nothing more can be spoken by this process.
    Broken(anyhow::Error),
    /// The voice connection dropped, or was re-established, before or while
    /// it played; it is played again.
    Interrupted,
}

async fn speak_line(voice: &mut Voice, speech: &SpeechWorker, request: &QueuedSpeech) -> Spoken {
    if let Err(error) = request.validate() {
        return Spoken::Failed(error);
    }
    // A line is spoken in pieces of whole sentences up to MAX_PIECE_CHARS,
    // usually one piece, and a piece while it is synthesized: it starts
    // playing once its first hop of audio is decoded (or a little more, when
    // synthesis is measured to run slower than playback), and the next piece
    // is synthesized once it is. The line is still the unit of the queue: a
    // piece that fails or is interrupted settles the whole line, and an
    // interrupted line is spoken again from its start.
    let sentences = request.pieces();
    let asked = std::time::Instant::now();
    let mut next = sentences.first().map(|first| speech.request(first.clone()));
    for (index, sentence) in sentences.iter().enumerate() {
        let started = std::time::Instant::now();
        let mut synthesis = next
            .take()
            .expect("each sentence is requested before it is spoken");
        let buffered = match synthesis.prebuffer().await {
            Ok(buffered) => buffered,
            Err(unspoken) => return unspoken.into(),
        };
        next = sentences
            .get(index + 1)
            .map(|following| speech.request(following.clone()));
        eprintln!(
            "[discord] the first {:.1} s of speech came in {:.1} s (sentence {} of {}, {:.1} s after the line was taken): {}",
            buffered.len() as f64 / f64::from(SAMPLE_RATE),
            started.elapsed().as_secs_f64(),
            index + 1,
            sentences.len(),
            asked.elapsed().as_secs_f64(),
            sentence.text
        );
        match play(voice, buffered, synthesis).await {
            Spoken::Played => {}
            other => return other,
        }
    }
    Spoken::Played
}

/// Play one sentence while the rest of it is synthesized, and wait for it to
/// end: the track starts with what is `buffered`, the rest is appended as it
/// is decoded, and the track ends once all of it has played. A synthesis
/// that fails part way settles the line as the failure it is, however much
/// of it was heard.
async fn play(voice: &mut Voice, buffered: Vec<f32>, mut synthesis: Synthesis) -> Spoken {
    // The count first: a loss after it is seen, whether or not the
    // connection is still down by the time the speaker looks.
    let since = voice.interruptions.load(Ordering::SeqCst);
    if !*voice.connected.borrow_and_update() {
        return Spoken::Interrupted;
    }
    let pcm = Growing::default();
    pcm.push(&buffered);
    let track = voice
        .driver
        .lock()
        .await
        .play_input(RawAdapter::new(pcm.clone(), SAMPLE_RATE, 1).into());
    let started = std::time::Instant::now();
    // How the line ended is part of what happened: a track that errored or
    // was stopped is not a line that was heard. songbird drops a track the
    // moment it ends, so the outcome comes from its own End and Error events,
    // never from polling a handle that is already gone.
    let (reported, outcome) = oneshot::channel();
    let reported = Arc::new(std::sync::Mutex::new(Some(reported)));
    for event in [songbird::TrackEvent::End, songbird::TrackEvent::Error] {
        if let Err(error) = track.add_event(
            songbird::Event::Track(event),
            TrackOutcome(reported.clone()),
        ) {
            let _ = track.stop();
            return Spoken::Failed(anyhow!("watch the spoken line: {error}"));
        }
    }
    // The time limit counts from the sentence's length, known once the last
    // of it is synthesized; a synthesis that fails before then ends the wait
    // itself.
    let (length, known) = oneshot::channel::<f64>();
    let limit = async move {
        match known.await {
            Ok(seconds) => {
                let length = Duration::from_secs_f64(seconds) + Duration::from_secs(30);
                tokio::time::sleep_until(Instant::from_std(started) + length).await;
            }
            Err(_) => std::future::pending().await,
        }
    };
    let waiting = wait_line(
        outcome,
        limit,
        &mut voice.connected,
        &voice.interruptions,
        since,
    );
    let feeding = feed(&mut synthesis, &pcm, length);
    tokio::pin!(waiting, feeding);
    let mut fed = false;
    let (ended, interrupted) = loop {
        tokio::select! {
            ended = &mut waiting => break ended,
            result = &mut feeding, if !fed => match result {
                Ok(()) => fed = true,
                Err(unspoken) => {
                    let _ = track.stop();
                    return unspoken.into();
                }
            },
        }
    };
    let played = started.elapsed().as_secs_f64();
    let underruns = pcm.underruns();
    if underruns > 0 {
        eprintln!(
            "[discord] playback caught up with synthesis {underruns} times; each added {UNDERRUN_MS} ms of silence"
        );
    }
    settle(ended, interrupted, played, || {
        let _ = track.stop();
    })
}

/// Append the rest of a sentence to its playing track as it is synthesized,
/// mark the track's audio complete, and send the sentence's length in
/// seconds.
async fn feed(
    synthesis: &mut Synthesis,
    pcm: &Growing,
    length: oneshot::Sender<f64>,
) -> Result<(), Unspoken> {
    while let Some(chunk) = synthesis.next().await? {
        pcm.push(&chunk);
    }
    let seconds = pcm.end();
    eprintln!(
        "[discord] synthesized {seconds:.1} s of speech in {:.1} s",
        synthesis.requested.elapsed().as_secs_f64()
    );
    let _ = length.send(seconds);
    Ok(())
}

/// Silence the mixer reads when it has played everything synthesized so far:
/// one mixer tick.
const UNDERRUN_MS: usize = 20;
const UNDERRUN_BYTES: usize = SAMPLE_RATE as usize / 1000 * UNDERRUN_MS * 4;

/// A sentence's PCM as songbird's mixer reads it while synthesis still
/// appends to it: mono f32 little-endian bytes behind a [`RawAdapter`].
/// Reading never blocks the mixer thread and never ends the track early:
/// when the mixer has read everything synthesized so far it reads one tick
/// of silence and comes back, and only once the sentence is complete and
/// read does reading end, which ends the track.
#[derive(Clone, Default)]
struct Growing(Arc<std::sync::Mutex<Unread>>);

#[derive(Default)]
struct Unread {
    bytes: std::collections::VecDeque<u8>,
    /// Bytes of an underrun's silence still to read before `bytes`.
    silence: usize,
    complete: bool,
    samples: usize,
    underruns: usize,
}

impl Growing {
    fn unread(&self) -> std::sync::MutexGuard<'_, Unread> {
        // Bytes left by a panicking holder are still bytes to play.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn push(&self, samples: &[f32]) {
        let mut unread = self.unread();
        unread.samples += samples.len();
        for sample in samples {
            unread.bytes.extend(sample.clamp(-1.0, 1.0).to_le_bytes());
        }
    }

    /// No more is coming: once what is here is read, the track ends. The
    /// sentence's length in seconds.
    fn end(&self) -> f64 {
        let mut unread = self.unread();
        unread.complete = true;
        unread.samples as f64 / f64::from(SAMPLE_RATE)
    }

    fn underruns(&self) -> usize {
        self.unread().underruns
    }
}

impl std::io::Read for Growing {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut unread = self.unread();
        if unread.silence == 0 && unread.bytes.is_empty() {
            if unread.complete || buf.is_empty() {
                return Ok(0);
            }
            unread.silence = UNDERRUN_BYTES;
            unread.underruns += 1;
        }
        if unread.silence > 0 {
            let count = buf.len().min(unread.silence);
            buf[..count].fill(0);
            unread.silence -= count;
            return Ok(count);
        }
        unread.bytes.read(buf)
    }
}

impl std::io::Seek for Growing {
    fn seek(&mut self, _: std::io::SeekFrom) -> std::io::Result<u64> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

impl symphonia::core::io::MediaSource for Growing {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// The pieces a line is synthesized in: whole sentences packed in order into
/// pieces of at most [`MAX_PIECE_CHARS`], so an ordinary reply is a single
/// generation and its cadence is not reset at every sentence (JP, 2026-10-10,
/// on the walk: "it feels a bit like the cadence might still be
/// sentence-wise"). A sentence ends after an end mark followed by a space or
/// a line break; a sentence longer than the limit is a piece of its own. A
/// line with no such mark is one sentence.
fn pieces(text: &str) -> Vec<String> {
    let mut pieces: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = text.trim().chars().peekable();
    while let Some(c) = chars.next() {
        current.push(c);
        let ends = matches!(c, '.' | '!' | '?' | ';' | ':');
        if c == '\n' || (ends && chars.peek().is_none_or(|next| next.is_whitespace())) {
            let piece = current.trim();
            if !piece.is_empty() {
                pieces.push(piece.to_owned());
            }
            current.clear();
        }
    }
    let rest = current.trim();
    if !rest.is_empty() {
        pieces.push(rest.to_owned());
    }
    let mut packed: Vec<String> = Vec::new();
    for sentence in pieces {
        match packed.last_mut() {
            Some(last)
                if last.chars().count() + 1 + sentence.chars().count() <= MAX_PIECE_CHARS =>
            {
                last.push(' ');
                last.push_str(&sentence);
            }
            _ => packed.push(sentence),
        }
    }
    packed
}

/// Wait for a playing line: its track's End or Error event, the time limit
/// (`limit` completes once the line has played well past its length), or
/// the voice connection lost. Also whether any loss was counted since
/// `since`, the count before the line began to play, whichever of those came
/// first: a loss the task handled at the moment the track ended is ready
/// beside that end, and a connection lost and made again before the speaker
/// looked shows in `connected` only as up, while the count shows the loss.
/// A reconnect the driver makes on its own while the line plays is only
/// counted and leaves `connected` as it is, so it does not end the wait:
/// the track's End or Error event or the time limit does, and the count then
/// has the line spoken again.
async fn wait_line(
    outcome: oneshot::Receiver<PlayMode>,
    limit: impl std::future::Future<Output = ()>,
    connected: &mut watch::Receiver<bool>,
    interruptions: &AtomicU64,
    since: u64,
) -> (Ended, bool) {
    let lost = || interruptions.load(Ordering::SeqCst) != since;
    // The track's own report first when the limit is due at the same time.
    let reported = async {
        tokio::select! {
            biased;
            ended = outcome => match ended {
                Ok(state) => Ended::Reported(state),
                Err(_) => Ended::Unreported,
            },
            () = limit => Ended::TimedOut,
        }
    };
    let ended = tokio::select! {
        ended = reported => ended,
        // songbird pauses a track whose connection is gone rather than
        // ending it.
        _ = connected.wait_for(|up| !*up || lost()) => Ended::Disconnected,
    };
    (ended, lost())
}

/// What ended the wait for a playing line.
#[derive(Debug)]
enum Ended {
    /// The track's own End or Error event, with its final play state.
    Reported(PlayMode),
    /// The track went without reporting how.
    Unreported,
    /// It was still playing well past its length.
    TimedOut,
    /// The voice connection stopped working, or was lost and made again.
    Disconnected,
}

/// How a line went, once its track is stopped. Whatever ended the wait, the
/// track is stopped first (a no-op for one that ended): a line spoken again
/// is a new track beside the old one, and an old one still playing, paused
/// or timed out would be heard twice.
fn settle(ended: Ended, interrupted: bool, played: f64, stop: impl FnOnce()) -> Spoken {
    stop();
    match ended {
        Ended::Disconnected => Spoken::Interrupted,
        // The driver lost or re-established the connection while the line
        // played, so part of it may have gone nowhere.
        _ if interrupted => Spoken::Interrupted,
        Ended::Reported(PlayMode::End) => {
            eprintln!("[discord] played for {played:.1} s");
            Spoken::Played
        }
        Ended::Reported(state) => {
            Spoken::Failed(anyhow!("the track ended {state:?} after {played:.1} s"))
        }
        Ended::Unreported => Spoken::Failed(anyhow!("the track ended without reporting how")),
        Ended::TimedOut => Spoken::Failed(anyhow!("still playing after {played:.0} s")),
    }
}

/// Reports a track's final play state once, from whichever of its End or
/// Error events fires.
struct TrackOutcome(Arc<std::sync::Mutex<Option<oneshot::Sender<PlayMode>>>>);

#[async_trait::async_trait]
impl songbird::EventHandler for TrackOutcome {
    async fn act(&self, context: &songbird::EventContext<'_>) -> Option<songbird::Event> {
        if let songbird::EventContext::Track([(state, _), ..]) = context {
            let sender = self.0.lock().ok().and_then(|mut slot| slot.take());
            if let Some(sender) = sender {
                let _ = sender.send(state.playing.clone());
            }
        }
        None
    }
}

/// Post the greeting in a text channel once the voice connection is up, with
/// the same REST call `discord send` makes. It is not stored in the
/// collection (the voice connection runs without a pile) unless the channel
/// is also an intake channel, where the gateway delivers it like any message.
async fn announce(token: String, channel: NonZeroU64, text: String) -> Result<()> {
    let channel = channel.to_string();
    tokio::task::spawn_blocking(move || super::operations::post_message(&token, &channel, &text))
        .await
        .context("the greeting's task stopped")?
        .context("post the greeting")?;
    Ok(())
}

/// The resident synthesizer, on a thread of its own: the model is loaded
/// once, before the first line, and never crosses a thread. A sentence's PCM
/// leaves the thread as it is decoded.
struct SpeechWorker {
    requests: std::sync::mpsc::Sender<Request>,
    /// The rate the last complete sentence was synthesized at, in seconds of
    /// audio per second, once one was measured.
    rate: Arc<std::sync::Mutex<Option<f64>>>,
}

enum Request {
    Ready(oneshot::Sender<Result<()>>),
    Speak(QueuedSpeech, mpsc::UnboundedSender<Piece>),
}

/// What the speech thread sends of one sentence, in order: its estimated
/// length in seconds, its PCM as it is decoded with when it was, and how its
/// synthesis ended.
enum Piece {
    Estimate(f32),
    Pcm(Vec<f32>, std::time::Instant),
    End(Result<(), Unspoken>),
}

/// Why a line was not synthesized.
#[derive(Debug)]
enum Unspoken {
    /// This line cannot be spoken; the next one may.
    Line(anyhow::Error),
    /// The synthesizer is gone: a panic ended it (and may have left the
    /// model's lock poisoned), or its thread stopped.
    Synthesizer(anyhow::Error),
}

impl From<Unspoken> for Spoken {
    fn from(unspoken: Unspoken) -> Self {
        match unspoken {
            Unspoken::Line(error) => Spoken::Failed(error),
            Unspoken::Synthesizer(error) => Spoken::Broken(error),
        }
    }
}

/// What the speech thread speaks with: the resident synthesizer, or a
/// stand-in in the tests.
trait Voicing {
    type Utterance: Utterance;
    /// Load the model, before the first line.
    fn prime(&self) -> Result<()>;
    /// Start synthesizing `text`: its estimated length in seconds, and its
    /// PCM to come.
    fn start(&self, text: &str, options: &SpeechOptions) -> Result<(f32, Self::Utterance)>;
}

/// One sentence's PCM as it is decoded.
trait Utterance {
    fn next_chunk(&mut self) -> Option<Vec<f32>>;
    /// How synthesis ended, once every chunk is read.
    fn finish(self) -> Result<()>;
}

impl Voicing for Synthesizer {
    type Utterance = mary::speak::SpeakStream;

    fn prime(&self) -> Result<()> {
        Synthesizer::prime(self)
    }

    fn start(&self, text: &str, options: &SpeechOptions) -> Result<(f32, Self::Utterance)> {
        let prepared = Synthesizer::start_with_options(self, text, options)?;
        Ok((prepared.estimated_seconds, prepared.stream))
    }
}

impl Utterance for mary::speak::SpeakStream {
    fn next_chunk(&mut self) -> Option<Vec<f32>> {
        self.next()
    }

    fn finish(self) -> Result<()> {
        mary::speak::SpeakStream::finish(self)
    }
}

impl SpeechWorker {
    fn start(sources: ModelSources) -> Self {
        Self::spawn(move || Synthesizer::new(sources))
    }

    /// The speech thread, speaking with what `make` builds on it.
    fn spawn<V: Voicing>(make: impl FnOnce() -> V + Send + 'static) -> Self {
        let (requests, inbox) = std::sync::mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("discord-speech".to_owned())
            .spawn(move || {
                let initialized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let voicing = make();
                    let primed = voicing.prime();
                    (voicing, primed)
                }));
                let (voicing, primed_error) = match initialized {
                    Ok((voicing, primed)) => {
                        let err = primed.as_ref().err().map(|error| format!("{error:#}"));
                        (Some(voicing), err)
                    }
                    Err(_) => (None, Some("initialization panicked".to_owned())),
                };
                for request in inbox {
                    match request {
                        Request::Ready(reply) => {
                            let _ = reply.send(match &primed_error {
                                None => Ok(()),
                                Some(error) => Err(anyhow!("load the voice model: {error}")),
                            });
                        }
                        Request::Speak(request, pieces) => {
                            let Some(ref voicing) = voicing else {
                                let _ = pieces.send(Piece::End(Err(Unspoken::Synthesizer(
                                    anyhow!("speech worker failed during initialization"),
                                ))));
                                return;
                            };
                            let spoken =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    synthesize(voicing, &request, &pieces)
                                }));
                            let Ok(spoken) = spoken else {
                                // A panic can leave the resident synthesizer
                                // half updated and its lock poisoned: it
                                // speaks no more.
                                let _ = pieces.send(Piece::End(Err(Unspoken::Synthesizer(
                                    anyhow!("synthesis panicked"),
                                ))));
                                return;
                            };
                            let _ = pieces.send(Piece::End(spoken.map_err(Unspoken::Line)));
                        }
                    }
                }
            })
            .expect("spawn the speech thread");
        Self {
            requests,
            rate: Arc::default(),
        }
    }

    async fn ready(&self) -> Result<()> {
        let (reply, answer) = oneshot::channel();
        self.requests
            .send(Request::Ready(reply))
            .map_err(|_| anyhow!("the speech thread stopped"))?;
        answer
            .await
            .map_err(|_| anyhow!("the speech thread stopped"))?
    }

    /// Ask for `text` now, without waiting: the thread synthesizes it after
    /// what was asked for before, while the caller plays.
    fn request(&self, request: QueuedSpeech) -> Synthesis {
        let (pieces, receiver) = mpsc::unbounded_channel();
        let sent = self.requests.send(Request::Speak(request, pieces)).is_ok();
        Synthesis {
            pieces: sent.then_some(receiver),
            requested: std::time::Instant::now(),
            estimate: 0.0,
            production: Production::default(),
            rate: self.rate.clone(),
            ended: false,
        }
    }
}

/// Synthesize `text` into `pieces` as it is decoded.
fn synthesize<V: Voicing>(
    voicing: &V,
    request: &QueuedSpeech,
    pieces: &mpsc::UnboundedSender<Piece>,
) -> Result<()> {
    request.validate()?;
    let (estimate, mut utterance) = voicing.start(&request.text, &request.options)?;
    let _ = pieces.send(Piece::Estimate(estimate));
    let mut samples = 0;
    while let Some(chunk) = utterance.next_chunk() {
        if chunk.is_empty() {
            continue;
        }
        anyhow::ensure!(
            chunk.iter().all(|sample| sample.is_finite()),
            "synthesis returned a non-finite sample"
        );
        samples += chunk.len();
        if pieces
            .send(Piece::Pcm(chunk, std::time::Instant::now()))
            .is_err()
        {
            // Nobody listens any more, the line has ended: dropping the
            // utterance stops its synthesis at its next hop.
            return Ok(());
        }
    }
    utterance.finish()?;
    anyhow::ensure!(samples > 0, "synthesis returned no audio samples");
    Ok(())
}

/// One requested sentence, read as its PCM arrives.
struct Synthesis {
    pieces: Option<mpsc::UnboundedReceiver<Piece>>,
    requested: std::time::Instant,
    /// Its estimated length in seconds, once the speech thread has begun it.
    estimate: f32,
    production: Production,
    /// The speaker's last measured synthesis rate, shared by its sentences.
    rate: Arc<std::sync::Mutex<Option<f64>>>,
    ended: bool,
}

impl Synthesis {
    /// The sentence's next PCM as it is decoded; `None` once all of it came.
    async fn next(&mut self) -> Result<Option<Vec<f32>>, Unspoken> {
        let stopped = || Unspoken::Synthesizer(anyhow!("the speech thread stopped"));
        if self.ended {
            return Ok(None);
        }
        let pieces = self.pieces.as_mut().ok_or_else(stopped)?;
        loop {
            match pieces.recv().await.ok_or_else(stopped)? {
                Piece::Estimate(seconds) => self.estimate = seconds,
                Piece::Pcm(pcm, at) => {
                    self.production.observe(pcm.len(), at);
                    return Ok(Some(pcm));
                }
                Piece::End(result) => {
                    result?;
                    self.ended = true;
                    if let Some(rate) = self.production.rate() {
                        *self
                            .rate
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(rate);
                    }
                    return Ok(None);
                }
            }
        }
    }

    /// Wait for enough of the sentence to start playing it: its first hop,
    /// and more while the synthesis rate says playback would catch up with
    /// synthesis before the end ([`prebuffer_target_secs`]). The rate is this
    /// sentence's own once two hops have come, before that the last
    /// sentence's; with none measured yet, the first hop starts it.
    async fn prebuffer(&mut self) -> Result<Vec<f32>, Unspoken> {
        let mut buffered = Vec::new();
        while let Some(pcm) = self.next().await? {
            buffered.extend_from_slice(&pcm);
            let known = *self
                .rate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(rate) = self.production.rate().or(known) else {
                break;
            };
            // Comfortably faster than real time: the first hop is enough.
            // Breeze ramps its first hops (2, 2, 3, 5 frames, then 8) so the
            // next one lands before the first runs out at about twice real
            // time (2026-10-11, mary breeze/early-hop); the half-second floor
            // of prebuffer_target_secs is for slower synthesis.
            if rate >= FAST_ENOUGH_RATE {
                break;
            }
            let seconds = buffered.len() as f32 / SAMPLE_RATE as f32;
            if seconds >= prebuffer_target_secs(self.estimate, rate as f32) {
                break;
            }
        }
        Ok(buffered)
    }
}

/// How fast a sentence's PCM was produced: seconds of audio per second, from
/// its first chunk to its latest.
#[derive(Default)]
struct Production {
    first: Option<std::time::Instant>,
    latest: Option<std::time::Instant>,
    samples_after_first: usize,
}

impl Production {
    fn observe(&mut self, samples: usize, at: std::time::Instant) {
        if self.first.is_none() {
            self.first = Some(at);
        } else {
            self.samples_after_first += samples;
            self.latest = Some(at);
        }
    }

    fn rate(&self) -> Option<f64> {
        let wall = self.latest?.duration_since(self.first?).as_secs_f64();
        (wall > 0.0).then(|| self.samples_after_first as f64 / f64::from(SAMPLE_RATE) / wall)
    }
}

fn snowflake(value: &Value) -> Option<u64> {
    value.as_str().and_then(|id| id.parse().ok())
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_ordinary_line_is_one_piece_and_a_long_one_is_cut_between_sentences() {
        assert_eq!(
            pieces("Yes. The willows really are Lovecraftian! And the lamps were just coming on.\nGood morning."),
            ["Yes. The willows really are Lovecraftian! And the lamps were just coming on. Good morning."]
        );
        assert_eq!(
            pieces("A line with no end mark"),
            ["A line with no end mark"]
        );
        assert_eq!(
            pieces("It costs 0.5 s, e.g. here."),
            ["It costs 0.5 s, e.g. here."]
        );
        assert_eq!(pieces("  "), Vec::<String>::new());
        let sentence = format!("{}.", "word ".repeat(30).trim_end()); // 150 characters
        let line = [sentence.as_str(); 5].join(" ");
        let cut = pieces(&line);
        assert_eq!(cut.len(), 3);
        assert!(cut
            .iter()
            .all(|piece| piece.chars().count() <= MAX_PIECE_CHARS));
        assert_eq!(cut.join(" "), line);
        let long = format!("{}.", "word ".repeat(100).trim_end());
        assert_eq!(pieces(&long), [long.clone()]);
    }

    use super::*;

    #[tokio::test]
    async fn first_prefetched_and_next_request_keep_their_own_options() {
        struct RecordingVoice(Arc<std::sync::Mutex<Vec<QueuedSpeech>>>);
        impl Voicing for RecordingVoice {
            type Utterance = FakeUtterance;
            fn prime(&self) -> Result<()> {
                Ok(())
            }
            fn start(&self, text: &str, options: &SpeechOptions) -> Result<(f32, Self::Utterance)> {
                self.0.lock().unwrap().push(QueuedSpeech {
                    text: text.into(),
                    options: options.clone(),
                });
                FakeVoice::new(vec![vec![0.1; 240]], &Arc::default()).start(text, options)
            }
        }
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let speech = SpeechWorker::spawn(move || RecordingVoice(log));
        let options = SpeechOptions {
            direction: Some("Professional".into()),
            cfg_scale: Some(2.0),
            ..Default::default()
        };
        let line = QueuedSpeech {
            text: format!(
                "(laugh) {}. (sigh) {}.",
                "word ".repeat(70),
                "next ".repeat(70)
            ),
            options: options.clone(),
        };
        let sentences = line.pieces();
        assert!(sentences.len() >= 2);
        let mut first = speech.request(sentences[0].clone());
        let mut prefetched = speech.request(sentences[1].clone());
        drain(&mut first).await.unwrap();
        drain(&mut prefetched).await.unwrap();
        let invalid = QueuedSpeech {
            text: "Not spoken".into(),
            options: SpeechOptions {
                direction: Some(" ".into()),
                ..Default::default()
            },
        };
        assert!(drain(&mut speech.request(invalid)).await.is_err());
        drain(&mut speech.request("Plain next request.".into()))
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], sentences[0]);
        assert_eq!(seen[1], sentences[1]);
        assert!(seen[2].options.is_default());
        assert!(seen[0].text.contains("(laugh)"));
        assert!(seen[1].text.contains("(sigh)"));
    }
    use serde_json::json;
    use std::io::Read;

    fn join() -> VoiceJoin {
        VoiceJoin::new(NonZeroU64::new(7).unwrap(), NonZeroU64::new(8).unwrap())
    }

    fn ready(user: &str) -> Value {
        json!({"t": "READY", "d": {"user": {"id": user}}})
    }

    fn state(user: &str, session: &str) -> Value {
        json!({"t": "VOICE_STATE_UPDATE", "d": {
            "guild_id": "7", "channel_id": "8", "user_id": user, "session_id": session
        }})
    }

    fn server(token: &str, endpoint: Value) -> Value {
        json!({"t": "VOICE_SERVER_UPDATE", "d": {"guild_id": "7", "token": token, "endpoint": endpoint}})
    }

    fn halves(voice: Option<VoiceChange>) -> (String, String) {
        let Some(VoiceChange::Connect(info)) = voice else {
            panic!("expected a connection, got {voice:?}");
        };
        (info.session_id, info.token)
    }

    #[test]
    fn a_voice_connection_needs_its_session_and_a_server_in_either_order() {
        let mut voice = join();
        assert!(voice.observe(&ready("42")).is_none());
        assert!(voice.observe(&state("99", "someone else")).is_none());
        assert!(voice.observe(&state("42", "s1")).is_none());
        let Some(VoiceChange::Connect(info)) =
            voice.observe(&server("t1", json!("voice.example:443")))
        else {
            panic!("both halves are known");
        };
        assert_eq!(info.user_id, UserId(NonZeroU64::new(42).unwrap()));
        assert_eq!(info.channel_id, ChannelId(NonZeroU64::new(8).unwrap()));
        assert_eq!((info.session_id, info.token), ("s1".into(), "t1".into()));
        // A server is handed to the driver once.
        assert!(voice.observe(&state("42", "s1")).is_none());

        // A new gateway session reuses nothing of the old voice session, and
        // its server may come first.
        assert!(voice.observe(&ready("42")).is_none());
        assert!(voice
            .observe(&server("t2", json!("voice.example:443")))
            .is_none());
        assert_eq!(
            halves(voice.observe(&state("42", "s2"))),
            ("s2".into(), "t2".into())
        );

        // Discord moving the voice server: a new server for the same session.
        assert_eq!(
            halves(voice.observe(&server("t3", json!("elsewhere.example:443")))),
            ("s2".into(), "t3".into())
        );
    }

    /// A voice server update without an endpoint takes the server away:
    /// the connection to it is over, and the one not yet handed to the
    /// driver is forgotten, so the voice state that completes the session
    /// connects to nothing until a new server comes.
    #[test]
    fn a_voice_server_without_an_endpoint_is_gone_until_a_new_one_comes() {
        let mut voice = join();
        voice.observe(&ready("42"));
        assert!(voice
            .observe(&server("t1", json!("old.example:443")))
            .is_none());
        assert!(matches!(
            voice.observe(&server("t1", Value::Null)),
            Some(VoiceChange::ServerGone)
        ));
        assert!(voice.observe(&state("42", "s1")).is_none());
        let Some(VoiceChange::Connect(info)) =
            voice.observe(&server("t2", json!("new.example:443")))
        else {
            panic!("a new server connects");
        };
        assert_eq!(
            (
                info.session_id.as_str(),
                info.token.as_str(),
                info.endpoint.as_str()
            ),
            ("s1", "t2", "new.example:443")
        );
        // Connected, the server goes away again.
        assert!(matches!(
            voice.observe(&server("t2", Value::Null)),
            Some(VoiceChange::ServerGone)
        ));

        // The task waits for the new server instead of asking to join at
        // once, and asks again only if none has come by then. The driver
        // reporting the loss of the server that went away, before the null
        // endpoint or after it, neither brings that join forward nor has the
        // server that went away handed to it again.
        let (sender, connected) = watch::channel(false);
        let mut link = Link::new(sender, Arc::default());
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        link.join.now(start);
        assert_eq!(link.tick(start), (true, None));
        let (attempt, _) = link.connect(connection("t1", "old.example:443"));
        assert!(link.result(attempt, true, at(1)));
        for loss_first in [false, true] {
            let gone = if loss_first { at(200) } else { at(60) };
            let handed = loss_first.then(|| link.lost(gone).expect("the last connection"));
            link.server_gone(gone);
            if let Some((again, _)) = handed {
                assert!(!link.result(again, true, gone), "the server went away");
            }
            assert!(!*connected.borrow());
            assert!(link.lost(gone + Duration::from_secs(1)).is_none());
            assert_eq!(
                link.tick(gone + JOIN_CONFIRM - Duration::from_millis(1)),
                (false, None)
            );
            assert_eq!(link.tick(gone + JOIN_CONFIRM), (true, None));
            let (attempt, _) = link.connect(connection("t2", "new.example:443"));
            assert!(link.result(attempt, true, gone + JOIN_CONFIRM));
        }
    }

    fn connection(token: &str, endpoint: &str) -> ConnectionInfo {
        ConnectionInfo {
            channel_id: ChannelId(NonZeroU64::new(8).unwrap()),
            endpoint: endpoint.to_owned(),
            guild_id: GuildId(NonZeroU64::new(7).unwrap()),
            session_id: "s1".to_owned(),
            token: token.to_owned(),
            user_id: UserId(NonZeroU64::new(42).unwrap()),
        }
    }

    /// The control from the first review: a connection attempt's success
    /// arrives after the loss of the channel, of the voice server or of the
    /// connection was handled. It describes a connection that is gone, so it
    /// neither marks the voice connection working nor cancels the join that
    /// is due; after a driver loss the connection handed again decides.
    #[test]
    fn a_connection_result_from_before_a_loss_confirms_nothing() {
        let (sender, connected) = watch::channel(false);
        let mut link = Link::new(sender, Arc::default());
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        link.join.now(start);
        assert!(link.tick(start).0);
        for lose in [Link::left, Link::server_gone] {
            let (attempt, _) = link.connect(connection("t1", "voice.example:443"));
            lose(&mut link, at(1));
            assert!(!link.result(attempt, true, at(2)));
            assert!(!*connected.borrow());
            assert!(link.join.due.is_some(), "a join is still due");
            assert!(link.again().is_none(), "nothing is handed again");
        }
        // The driver loses the connection while a join is backing off (no
        // connection lasted since the first one): the connection is handed
        // again with the next join, and the success from before the loss
        // does not count meanwhile.
        let (attempt, _) = link.connect(connection("t1", "voice.example:443"));
        assert!(link.lost(at(3)).is_none());
        assert!(!link.result(attempt, true, at(4)));
        assert!(!*connected.borrow());
        let due = link.join.due.expect("a join is due");
        let (join, again) = link.tick(due);
        assert!(join);
        let (again, handed) = again.expect("the last connection");
        assert_eq!(handed, connection("t1", "voice.example:443"));
        // The driver could not reconnect: the next join hands it again.
        assert!(link.result(again, false, due + Duration::from_secs(1)));
        assert!(!*connected.borrow());
        let due = link.join.due.expect("a join is due");
        let (join, again) = link.tick(due);
        assert!(join);
        let (again, _) = again.expect("the last connection");
        assert!(link.result(again, true, due));
        assert!(*connected.borrow());
        assert!(link.join.due.is_none());
    }

    /// A connection lost right after it was made (a voice server dropping
    /// every connection after its handshake) is handed to the driver again
    /// at once only the first time; after that, with the joins, each wait
    /// longer.
    #[test]
    fn connections_lost_right_after_they_connect_are_handed_again_backing_off() {
        let (sender, _connected) = watch::channel(false);
        let mut link = Link::new(sender, Arc::default());
        let mut at = Instant::now();
        let (attempt, _) = link.connect(connection("t1", "voice.example:443"));
        assert!(link.result(attempt, true, at));
        at += JOIN_CONFIRM;
        let (again, _) = link.lost(at).expect("handed again at once");
        let mut waits = Vec::new();
        let mut again = again;
        for _ in 0..6 {
            assert!(link.result(again, true, at + Duration::from_secs(1)));
            let lost = at + Duration::from_secs(2);
            assert!(link.lost(lost).is_none());
            let due = link.join.due.expect("a join is due after a loss");
            waits.push((due - lost).as_secs());
            assert_eq!(link.tick(due - Duration::from_millis(1)), (false, None));
            at = due;
            let (join, handed) = link.tick(at);
            assert!(join);
            again = handed.expect("the last connection").0;
        }
        assert_eq!(waits, [5, 10, 20, 40, 60, 60]);
    }

    /// The second review's order: the driver gives up reconnecting to a
    /// voice server that went away only after the task handed it the new
    /// one, and the task hears of that loss after the new connection's
    /// success, or before it. The loss hands the new connection again, and
    /// the driver, which takes requests in order and now holds that very
    /// connection, answers at once (songbird 0.6.0's core,
    /// driver/tasks/mod.rs, ConnectWithResult): it works, and nothing is
    /// asked of the gateway.
    #[test]
    fn a_loss_of_an_older_connection_does_not_undo_a_newer_one() {
        let (sender, connected) = watch::channel(false);
        let mut link = Link::new(sender, Arc::default());
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        link.join.now(start);
        assert!(link.tick(start).0);
        let (first, _) = link.connect(connection("t1", "a.example:443"));
        assert!(link.result(first, true, at(1)));
        for (server, result_first) in [(100, false), (200, true)] {
            link.server_gone(at(server));
            let new = connection(&format!("t{server}"), "c.example:443");
            let (newer, _) = link.connect(new.clone());
            if result_first {
                assert!(link.result(newer, true, at(server + 10)));
                assert!(*connected.borrow());
            }
            let (again, handed) = link.lost(at(server + 11)).expect("the new connection");
            assert_eq!(handed, new);
            assert!(!*connected.borrow());
            assert_eq!(
                link.tick(at(server + 11)),
                (false, None),
                "the driver gets its time before the gateway is asked"
            );
            assert!(!link.result(newer, true, at(server + 11)));
            assert!(link.result(again, true, at(server + 11)));
            assert!(*connected.borrow());
            assert!(link.join.due.is_none());
            assert_eq!(link.tick(at(server + 600)), (false, None));
        }
    }

    /// A connection whose voice server no longer exists: the driver lost it
    /// and every attempt with it fails (the endpoint's host does not
    /// resolve), while Discord, which still has the bot in the channel,
    /// answers a join to that channel with nothing. Handed again at once and
    /// with the next join, it fails twice, and is then never handed again:
    /// the joins leave the channel first, backing off, until Discord answers
    /// with a new voice session and server.
    #[test]
    fn a_connection_that_keeps_failing_is_dropped_and_the_channel_left_and_joined_again() {
        let (sender, connected) = watch::channel(false);
        let mut link = Link::new(sender, Arc::default());
        let mut at = Instant::now();
        let stale = connection("t1", "gone.example:443");
        let (attempt, _) = link.connect(stale.clone());
        assert!(link.result(attempt, true, at));
        at += JOIN_CONFIRM;
        let (again, handed) = link.lost(at).expect("handed again at once");
        assert_eq!(handed, stale);
        at += Duration::from_secs(1);
        assert!(link.result(again, false, at));
        assert!(!link.rejoining, "one failure is not yet a rejoin");
        let due = link.join.due.expect("a join is due");
        assert!(!link.leave(due));
        let (join, again) = link.tick(due);
        assert!(join);
        let (again, handed) = again.expect("the last connection, once more");
        assert_eq!(handed, stale);
        assert!(!link.rejoining);
        at = due + Duration::from_secs(1);
        assert!(link.result(again, false, at));
        assert!(link.rejoining, "the next join leaves first");
        assert!(link.again().is_none(), "the stale connection is dropped");
        let mut last = at;
        for _ in 0..4 {
            let due = link.join.due.expect("a join is due");
            assert!(due > last);
            assert!(!link.leave(due - Duration::from_millis(1)));
            assert_eq!(link.tick(due), (false, None), "no join before the leave");
            assert!(link.leave(due), "the channel is left first");
            assert!(!link.leave(due), "once");
            // The join goes out with a later tick, apart from the leave: the
            // gateway sends only the newest voice state update it holds.
            let then = due + Duration::from_secs(1);
            assert_eq!(link.tick(then), (true, None), "then joined, nothing handed");
            assert!(link.rejoining, "unanswered, the next join leaves too");
            last = then;
        }
        assert!(!*connected.borrow());
    }

    /// The answer to a rejoin: the bot's own voice state out of the channel
    /// (the leave), then a voice state in it and a new voice server (the
    /// join). The leave's answer neither brings another join forward nor
    /// keeps the joins leaving; the new server is handed and its success
    /// confirms the join.
    #[test]
    fn a_rejoin_s_new_voice_server_is_handed_and_confirms_it() {
        let mut voice = join();
        voice.observe(&ready("42"));
        voice.observe(&state("42", "s1"));
        let Some(VoiceChange::Connect(stale)) =
            voice.observe(&server("t1", json!("gone.example:443")))
        else {
            panic!("a connection");
        };
        let (sender, connected) = watch::channel(false);
        let mut link = Link::new(sender, Arc::default());
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        link.join.now(start);
        assert!(link.tick(start).0);
        let (attempt, _) = link.connect(stale);
        assert!(link.result(attempt, true, at(1)));
        let (again, _) = link.lost(at(100)).expect("handed again at once");
        assert!(link.result(again, false, at(101)));
        let (join, again) = link.tick(link.join.due.expect("a join is due"));
        assert!(join);
        let (again, _) = again.expect("the last connection, once more");
        assert!(link.result(again, false, at(110)));
        let due = link.join.due.expect("a join is due");
        assert!(link.rejoining);
        assert!(link.leave(due), "the channel is left first");

        // The leave is answered before the next tick: the join goes out with
        // it, as the plain join it now is, and is the only one.
        let out = json!({"t": "VOICE_STATE_UPDATE", "d": {
            "guild_id": "7", "channel_id": null, "user_id": "42", "session_id": "s1"
        }});
        assert!(matches!(voice.observe(&out), Some(VoiceChange::Left)));
        link.left(due + Duration::from_millis(200));
        assert!(!link.rejoining, "the bot is out: a join suffices");
        assert_eq!(link.join.due, Some(due), "the leave asks for no other join");
        assert!(!link.leave(due + Duration::from_secs(1)));
        assert_eq!(link.tick(due + Duration::from_secs(1)), (true, None));
        assert!(voice.observe(&state("42", "s1")).is_none());
        let Some(VoiceChange::Connect(fresh)) =
            voice.observe(&server("t2", json!("new.example:443")))
        else {
            panic!("the new voice server connects");
        };
        let (attempt, handed) = link.connect(fresh);
        assert_eq!(handed.endpoint, "new.example:443");
        assert!(link.result(attempt, true, due + Duration::from_secs(1)));
        assert!(*connected.borrow());
        assert!(link.join.due.is_none());
        assert_eq!(link.tick(due + Duration::from_secs(600)), (false, None));
    }

    /// A loss whose reason says Discord no longer knows the voice session
    /// (close code 4006) or its server (4011): the connection is handed
    /// again at once only as an ordinary loss would be, which the driver
    /// answers at once if the loss was of an older connection; its first
    /// failure makes it stale. While the backoff runs, it is stale at once.
    #[test]
    fn a_loss_of_the_voice_session_leaves_and_joins_again() {
        use songbird::events::context_data::DisconnectReason;
        use songbird::model::CloseCode;
        let closed = |code| Some(DisconnectReason::WsClosed(Some(code)));
        assert!(session_gone(closed(CloseCode::SessionInvalid)));
        assert!(session_gone(closed(CloseCode::ServerNotFound)));
        assert!(!session_gone(closed(CloseCode::VoiceServerCrash)));
        assert!(!session_gone(Some(DisconnectReason::WsClosed(None))));
        assert!(!session_gone(Some(DisconnectReason::Io)));
        assert!(!session_gone(None));

        let (sender, _connected) = watch::channel(false);
        let mut link = Link::new(sender, Arc::default());
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let stale = connection("t1", "gone.example:443");
        let (attempt, _) = link.connect(stale.clone());
        assert!(link.result(attempt, true, at(1)));
        let (again, handed) = link.invalid(at(100)).expect("handed again at once");
        assert_eq!(handed, stale);
        assert!(!link.rejoining);
        assert!(link.result(again, false, at(101)));
        assert!(link.rejoining, "its first failure makes it stale");
        assert!(link.again().is_none());
        let due = link.join.due.expect("a join is due");
        assert!(link.leave(due));
        assert_eq!(link.tick(due + Duration::from_secs(1)), (true, None));
        let due = due + Duration::from_secs(1);

        // Connected again only briefly: the backoff runs, nothing is handed
        // at once, and the next join leaves first.
        let (attempt, _) = link.connect(stale.clone());
        assert!(!link.rejoining);
        assert!(link.result(attempt, true, due));
        assert!(link.invalid(due + Duration::from_secs(1)).is_none());
        assert!(link.rejoining);
        assert!(link.again().is_none());
        let due = link.join.due.expect("a join is due");
        assert_eq!(link.tick(due), (false, None), "no join before the leave");
        assert!(link.leave(due));
        assert_eq!(link.tick(due + Duration::from_secs(1)), (true, None));
    }

    /// A connection songbird gave up on while connecting is the attempt's
    /// own failure, reported by its result, not a loss that hands it again.
    #[test]
    fn only_a_connection_that_worked_can_be_lost() {
        use songbird::events::context_data::DisconnectKind;
        assert!(is_loss(DisconnectKind::Runtime, false));
        assert!(is_loss(DisconnectKind::Reconnect, false));
        assert!(!is_loss(DisconnectKind::Connect, false));
        assert!(!is_loss(DisconnectKind::Runtime, true));
    }

    /// However the wait for a playing line ended, its track is stopped
    /// before the line is spoken again: a timed-out track during which the
    /// driver reconnected is stopped too, not left beside its replay.
    #[test]
    fn a_line_s_track_is_stopped_however_it_ended() {
        let cases = [
            (Ended::TimedOut, true, "interrupted"),
            (Ended::TimedOut, false, "failed"),
            (Ended::Reported(PlayMode::End), true, "interrupted"),
            (Ended::Reported(PlayMode::End), false, "heard"),
            (Ended::Reported(PlayMode::Stop), false, "failed"),
            (Ended::Unreported, false, "failed"),
            (Ended::Disconnected, false, "interrupted"),
        ];
        for (ended, interrupted, expected) in cases {
            let case = format!("{ended:?}, interrupted: {interrupted}");
            let mut stopped = 0;
            let spoken = settle(ended, interrupted, 1.0, || stopped += 1);
            assert_eq!(stopped, 1, "{case}");
            let spoken = match spoken {
                Spoken::Played => "heard",
                Spoken::Failed(_) => "failed",
                Spoken::Broken(_) => "broken",
                Spoken::Interrupted => "interrupted",
            };
            assert_eq!(spoken, expected, "{case}");
        }
    }

    /// The review's R3: a loss the task or the driver observed while a line
    /// played is counted before the connection is marked down, so the line
    /// is spoken again rather than taken for heard. The track's end is ready
    /// beside the loss (the bot leaving the channel, the voice server going
    /// away and the driver being told to leave it, a loss the driver
    /// reported, a new connection replacing the working one), whichever the
    /// wait takes first; and a connection lost and made again before the
    /// speaker looked, which the watch alone shows as never down, ends the
    /// wait for a paused track at once instead of at its time limit.
    #[tokio::test]
    async fn a_loss_observed_while_a_line_played_is_never_heard() {
        let limit = Duration::from_secs(60);
        let playing = || {
            let (sender, mut connected) = watch::channel(false);
            let interruptions = Arc::new(AtomicU64::new(0));
            let mut link = Link::new(sender, interruptions.clone());
            let (attempt, _) = link.connect(connection("t1", "a.example:443"));
            assert!(link.result(attempt, true, Instant::now()));
            assert!(*connected.borrow_and_update());
            let since = interruptions.load(Ordering::SeqCst);
            (link, connected, interruptions, since)
        };
        let heard = |spoken: Spoken| matches!(spoken, Spoken::Played);
        type Lose = fn(&mut Link, Instant);
        let losses: [(&str, Lose); 4] = [
            ("left", Link::left),
            ("server gone", Link::server_gone),
            ("driver lost", |link, now| {
                link.lost(now);
            }),
            ("replaced", |link, _| {
                link.connect(connection("t9", "b.example:443"));
            }),
        ];
        for (what, lose) in losses {
            // Ready branches are taken in a random order: many rounds.
            for round in 0..32 {
                let (mut link, mut connected, interruptions, since) = playing();
                let (ends, outcome) = oneshot::channel();
                ends.send(PlayMode::End).unwrap();
                lose(&mut link, Instant::now());
                let (ended, interrupted) = wait_line(
                    outcome,
                    tokio::time::sleep(limit),
                    &mut connected,
                    &interruptions,
                    since,
                )
                .await;
                assert!(interrupted, "{what}, round {round}: the loss is counted");
                assert!(
                    !heard(settle(ended, interrupted, 1.0, || {})),
                    "{what}, round {round}"
                );
            }
        }

        // The voice server goes away and the new one's connection works
        // before the speaker looks: the watch shows only "up".
        for end_ready in [false, true] {
            let (mut link, mut connected, interruptions, since) = playing();
            let (ends, outcome) = oneshot::channel();
            link.server_gone(Instant::now());
            let (attempt, _) = link.connect(connection("t2", "b.example:443"));
            assert!(link.result(attempt, true, Instant::now()));
            assert!(*connected.borrow());
            // A paused track reports nothing; keep its sender.
            let _paused = if end_ready {
                ends.send(PlayMode::End).unwrap();
                None
            } else {
                Some(ends)
            };
            let (ended, interrupted) = tokio::time::timeout(
                Duration::from_secs(5),
                wait_line(
                    outcome,
                    tokio::time::sleep(limit),
                    &mut connected,
                    &interruptions,
                    since,
                ),
            )
            .await
            .expect("a loss ends the wait, however briefly the connection was down");
            assert!(interrupted);
            assert!(!heard(settle(ended, interrupted, 1.0, || {})));
        }

        // Without a loss, the track's end is a line heard.
        let (_link, mut connected, interruptions, since) = playing();
        let (ends, outcome) = oneshot::channel();
        ends.send(PlayMode::End).unwrap();
        let (ended, interrupted) = wait_line(
            outcome,
            tokio::time::sleep(limit),
            &mut connected,
            &interruptions,
            since,
        )
        .await;
        assert!(heard(settle(ended, interrupted, 1.0, || {})));
    }

    #[test]
    fn the_bot_taken_out_of_the_channel_has_left_it() {
        let mut voice = join();
        voice.observe(&ready("42"));
        voice.observe(&state("42", "s1"));
        let out = json!({"t": "VOICE_STATE_UPDATE", "d": {
            "guild_id": "7", "channel_id": null, "user_id": "42", "session_id": "s1"
        }});
        assert!(matches!(voice.observe(&out), Some(VoiceChange::Left)));
        let moved = json!({"t": "VOICE_STATE_UPDATE", "d": {
            "guild_id": "7", "channel_id": "9", "user_id": "42", "session_id": "s1"
        }});
        assert!(matches!(voice.observe(&moved), Some(VoiceChange::Left)));
        // Someone else leaving is nothing to the bot's connection.
        let other = json!({"t": "VOICE_STATE_UPDATE", "d": {
            "guild_id": "7", "channel_id": null, "user_id": "99", "session_id": "x"
        }});
        assert!(voice.observe(&other).is_none());
        // Nor is an older voice session of the bot's ending after a new one
        // is in the channel.
        voice.observe(&state("42", "s2"));
        let stale = json!({"t": "VOICE_STATE_UPDATE", "d": {
            "guild_id": "7", "channel_id": null, "user_id": "42", "session_id": "s1"
        }});
        assert!(voice.observe(&stale).is_none());
        // The re-join's state and server connect again.
        assert!(voice.observe(&state("42", "s3")).is_none());
        assert_eq!(
            halves(voice.observe(&server("t4", json!("voice.example:443")))),
            ("s3".into(), "t4".into())
        );
    }

    #[test]
    fn a_join_is_asked_for_again_until_a_connection_confirms_it() {
        let start = Instant::now();
        let mut join = Rejoin::default();
        assert!(!join.take(start, false), "nothing is due before a session");
        join.now(start);
        assert!(join.take(start, false));
        assert!(!join.take(start + Duration::from_secs(19), false));
        // Unconfirmed: asked again, each wait longer, up to a minute.
        assert!(join.take(start + JOIN_CONFIRM, false));
        let mut at = start + JOIN_CONFIRM;
        for _ in 0..6 {
            at += Duration::from_secs(60);
            assert!(join.take(at, false));
        }
        join.confirmed(at);
        assert!(!join.take(at + Duration::from_secs(600), false));
        // A connection that lasted resets the backoff: losing the channel
        // joins again at once, and a failed join after the usual wait.
        let lost = at + JOIN_CONFIRM;
        join.soon(lost);
        assert!(join.take(lost, false));
        join.soon(lost);
        assert!(!join.take(lost + Duration::from_secs(4), false));
        assert!(join.take(lost + Duration::from_secs(5), false));

        // A new session asks once even while the old voice connection works;
        // that connection then confirms it instead of a repeat.
        let mut join = Rejoin::default();
        join.now(start);
        assert!(join.take(start, true));
        assert!(!join.take(start + JOIN_CONFIRM, true));
        assert!(!join.take(start + JOIN_CONFIRM * 10, false));
        assert_eq!(Rejoin::wait(1), Duration::from_secs(5));
        assert_eq!(Rejoin::wait(4), Duration::from_secs(40));
        assert_eq!(Rejoin::wait(9), Duration::from_secs(60));
    }

    /// Connections that work and are lost a second later (another process on
    /// the same token taking the channel back) are joins that did not work:
    /// the bot backs off instead of taking the channel back every second.
    #[test]
    fn a_connection_lost_right_after_it_connected_backs_off() {
        let mut at = Instant::now();
        let mut join = Rejoin::default();
        join.now(at);
        assert!(join.take(at, false));
        let mut waits = Vec::new();
        for _ in 0..6 {
            join.confirmed(at + Duration::from_secs(1));
            let lost = at + Duration::from_secs(2);
            join.soon(lost);
            let due = join.due.expect("a join is due after a loss");
            waits.push((due - lost).as_secs());
            assert!(!join.take(due - Duration::from_millis(1), false));
            at = due;
            assert!(join.take(at, false));
        }
        assert_eq!(waits, [5, 10, 20, 40, 60, 60]);
    }

    /// A sentence's PCM read as the mixer reads it: what synthesis has
    /// appended, a tick of silence whenever it has not caught up (never the
    /// end), and the end only once the sentence is complete and read.
    #[test]
    fn a_growing_sentence_reads_silence_until_it_is_complete() {
        let mut pcm = Growing::default();
        let mut buf = [7u8; 4096];
        pcm.push(&[0.5, -2.0]);
        assert_eq!(pcm.read(&mut buf).unwrap(), 8);
        assert_eq!(
            buf[..8],
            [0.5f32.to_le_bytes(), (-1.0f32).to_le_bytes()].concat()
        );
        // Synthesis is behind: one tick of silence, as often as asked.
        for underrun in 1..=2 {
            assert_eq!(pcm.read(&mut buf).unwrap(), UNDERRUN_BYTES);
            assert!(buf[..UNDERRUN_BYTES].iter().all(|byte| *byte == 0));
            assert_eq!(pcm.underruns(), underrun);
        }
        // A tick of silence begun is finished before what came meanwhile,
        // so samples stay aligned whatever the reads' sizes.
        assert_eq!(pcm.read(&mut buf[..100]).unwrap(), 100);
        pcm.push(&[0.25]);
        assert_eq!(pcm.read(&mut buf).unwrap(), UNDERRUN_BYTES - 100);
        assert_eq!(pcm.end(), 3.0 / f64::from(SAMPLE_RATE));
        assert_eq!(pcm.read(&mut buf).unwrap(), 4);
        assert_eq!(buf[..4], 0.25f32.to_le_bytes());
        assert_eq!(pcm.read(&mut buf).unwrap(), 0, "complete and read: the end");
        assert_eq!(pcm.underruns(), 3);
    }

    /// The mixer's own read path, songbird's probe and raw reader over
    /// symphonia's buffered stream, then `next_packet` as its mixer calls it:
    /// a sentence that synthesis has not caught up with plays silence instead
    /// of ending its track, and every sample arrives in order.
    #[test]
    fn a_growing_sentence_reads_through_songbird_without_ending_early() {
        use songbird::input::codecs::{get_codec_registry, get_probe};
        use songbird::input::{AudioStream, LiveInput};
        use symphonia::core::audio::{AudioBufferRef, Signal};

        let pcm = Growing::default();
        let hop = |offset: f32| -> Vec<f32> {
            (0..4800)
                .map(|i| offset + (i % 97) as f32 / 400.0)
                .collect()
        };
        pcm.push(&hop(0.0));
        let raw = LiveInput::Raw(AudioStream {
            input: Box::new(RawAdapter::new(pcm.clone(), SAMPLE_RATE, 1)),
        });
        let Ok(LiveInput::Parsed(mut parsed)) = raw.promote(get_codec_registry(), get_probe())
        else {
            panic!("songbird parses the raw f32 stream");
        };
        let packet = |parsed: &mut songbird::input::Parsed| -> Option<Vec<f32>> {
            let packet = parsed.format.next_packet().ok()?;
            match parsed.decoder.decode(&packet).unwrap() {
                AudioBufferRef::F32(audio) => Some(audio.chan(0).to_vec()),
                _ => panic!("raw f32 decodes to f32"),
            }
        };
        let mut heard = Vec::new();
        while heard.len() < 4800 {
            heard.extend(packet(&mut parsed).expect("the first hop plays"));
        }
        for _ in 0..50 {
            let silence = packet(&mut parsed).expect("an underrun does not end the track");
            assert!(silence.iter().all(|sample| *sample == 0.0));
        }
        let underruns = pcm.underruns();
        pcm.push(&hop(0.5));
        pcm.end();
        while let Some(samples) = packet(&mut parsed) {
            heard.extend(samples);
        }
        assert_eq!(heard[..4800], hop(0.0));
        assert_eq!(
            heard[4800..],
            hop(0.5),
            "after {underruns} ticks of silence"
        );
        assert_eq!(underruns, 50);
    }

    /// A speech thread stand-in: fixed chunks per sentence, a pause before
    /// each, and what became of each utterance in `log`.
    struct FakeVoice {
        chunks: Vec<Vec<f32>>,
        pause: Duration,
        fail: Option<&'static str>,
        log: Arc<std::sync::Mutex<Vec<String>>>,
    }

    struct FakeUtterance {
        text: String,
        chunks: std::collections::VecDeque<Vec<f32>>,
        pause: Duration,
        fail: Option<&'static str>,
        read: usize,
        finished: bool,
        log: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl FakeVoice {
        fn new(chunks: Vec<Vec<f32>>, log: &Arc<std::sync::Mutex<Vec<String>>>) -> Self {
            Self {
                chunks,
                pause: Duration::from_millis(2),
                fail: None,
                log: log.clone(),
            }
        }
    }

    impl Voicing for FakeVoice {
        type Utterance = FakeUtterance;

        fn prime(&self) -> Result<()> {
            Ok(())
        }

        fn start(&self, text: &str, _options: &SpeechOptions) -> Result<(f32, FakeUtterance)> {
            assert_ne!(text, "panic", "a synthesis that panics");
            Ok((
                2.0,
                FakeUtterance {
                    text: text.to_owned(),
                    chunks: self.chunks.clone().into(),
                    pause: self.pause,
                    fail: self.fail,
                    read: 0,
                    finished: false,
                    log: self.log.clone(),
                },
            ))
        }
    }

    impl Utterance for FakeUtterance {
        fn next_chunk(&mut self) -> Option<Vec<f32>> {
            std::thread::sleep(self.pause);
            let chunk = self.chunks.pop_front()?;
            self.read += 1;
            Some(chunk)
        }

        fn finish(mut self) -> Result<()> {
            self.finished = true;
            match self.fail {
                Some(error) => Err(anyhow!(error)),
                None => Ok(()),
            }
        }
    }

    impl Drop for FakeUtterance {
        fn drop(&mut self) {
            let ended = if self.finished { "finished" } else { "dropped" };
            self.log
                .lock()
                .unwrap()
                .push(format!("{}: {} chunks, {ended}", self.text, self.read));
        }
    }

    async fn drain(synthesis: &mut Synthesis) -> Result<Vec<Vec<f32>>, Unspoken> {
        let mut chunks = Vec::new();
        while let Some(chunk) = synthesis.next().await? {
            chunks.push(chunk);
        }
        Ok(chunks)
    }

    #[tokio::test]
    async fn a_sentence_s_pcm_leaves_the_speech_thread_chunk_by_chunk() {
        let log = Arc::default();
        let chunks = vec![vec![0.25; 4], vec![0.5; 4], vec![-0.5; 2]];
        let voice = FakeVoice::new(chunks.clone(), &log);
        let speech = SpeechWorker::spawn(move || voice);
        speech.ready().await.unwrap();
        // Both asked at once, as a line asks for its next sentence while
        // one plays: each comes whole and in order.
        let mut one = speech.request("one".into());
        let mut two = speech.request("two".into());
        assert_eq!(
            one.prebuffer().await.unwrap(),
            chunks[0],
            "nothing measured: one hop"
        );
        assert_eq!(one.estimate, 2.0);
        assert_eq!(drain(&mut one).await.unwrap(), chunks[1..]);
        assert!(
            one.next().await.unwrap().is_none(),
            "an ended sentence stays ended"
        );
        assert!(
            speech.rate.lock().unwrap().is_some(),
            "its rate is measured"
        );
        assert_eq!(drain(&mut two).await.unwrap(), chunks);
        assert_eq!(
            *log.lock().unwrap(),
            ["one: 3 chunks, finished", "two: 3 chunks, finished"]
        );
    }

    /// Playing starts after one hop unless the rate measured so far says the
    /// buffer would run dry; then it waits for more.
    #[tokio::test]
    async fn a_slow_synthesis_buffers_another_hop_before_playing() {
        let log = Arc::default();
        // A hop of 8 frames, two thirds of a second; sentences of two seconds.
        let hop = vec![0.0; SAMPLE_RATE as usize * 2 / 3];
        let voice = FakeVoice::new(vec![hop.clone(); 4], &log);
        let speech = SpeechWorker::spawn(move || voice);
        for (known, hops) in [(None, 1), (Some(0.5), 2), (Some(2.0), 1)] {
            *speech.rate.lock().unwrap() = known;
            let buffered = speech.request("sentence".into()).prebuffer().await.unwrap();
            assert_eq!(buffered.len(), hops * hop.len(), "known rate {known:?}");
        }
    }

    /// A sentence the line stops listening to stops being synthesized, and
    /// the thread goes on with the next.
    #[tokio::test]
    async fn a_dropped_sentence_stops_its_synthesis() {
        let log = Arc::default();
        let voice = FakeVoice::new(vec![vec![0.1; 4]; 50], &log);
        let speech = SpeechWorker::spawn(move || voice);
        let mut one = speech.request("one".into());
        assert!(one.next().await.unwrap().is_some());
        drop(one);
        let mut two = speech.request("two".into());
        assert_eq!(drain(&mut two).await.unwrap().len(), 50);
        let log = log.lock().unwrap();
        assert!(
            log[0].starts_with("one: ") && log[0].ends_with(", dropped"),
            "{log:?}"
        );
        assert_eq!(log[1], "two: 50 chunks, finished");
    }

    /// A synthesis that fails part way fails its line, however much of it
    /// has been read; one that panics breaks the synthesizer for good.
    #[tokio::test]
    async fn a_synthesis_failing_part_way_settles_as_before() {
        let log = Arc::default();
        let mut voice = FakeVoice::new(vec![vec![0.1; 4]], &log);
        voice.fail = Some("ended at FrameLimit");
        let speech = SpeechWorker::spawn(move || voice);
        let mut capped = speech.request("capped".into());
        assert!(capped.next().await.unwrap().is_some());
        let failed = capped.next().await.unwrap_err();
        assert!(
            matches!(&failed, Unspoken::Line(error) if error.to_string().contains("FrameLimit"))
        );
        assert!(matches!(Spoken::from(failed), Spoken::Failed(_)));

        let speech = SpeechWorker::spawn({
            let log = log.clone();
            move || FakeVoice::new(vec![vec![f32::NAN]], &log)
        });
        let unheard = drain(&mut speech.request("nan".into())).await.unwrap_err();
        assert!(
            matches!(&unheard, Unspoken::Line(error) if error.to_string().contains("non-finite"))
        );

        let speech = SpeechWorker::spawn({
            let log = log.clone();
            move || FakeVoice::new(Vec::new(), &log)
        });
        let silent = drain(&mut speech.request("empty".into()))
            .await
            .unwrap_err();
        assert!(matches!(&silent, Unspoken::Line(error) if error.to_string().contains("no audio")));
        assert!(matches!(
            drain(&mut speech.request("panic".into()))
                .await
                .unwrap_err(),
            Unspoken::Synthesizer(_)
        ));
        let gone = drain(&mut speech.request("after".into()))
            .await
            .unwrap_err();
        assert!(
            matches!(&gone, Unspoken::Synthesizer(error) if error.to_string().contains("stopped"))
        );
        assert!(matches!(Spoken::from(gone), Spoken::Broken(_)));
    }

    #[tokio::test]
    async fn speech_worker_reports_prime_error_and_prime_panic() {
        struct FailingPrime {
            panic: bool,
        }
        impl Voicing for FailingPrime {
            type Utterance = FakeUtterance;
            fn prime(&self) -> Result<()> {
                if self.panic {
                    panic!("simulated CUDA OOM during Breeze load");
                }
                Err(anyhow!("simulated Breeze load error"))
            }
            fn start(&self, _text: &str, _options: &SpeechOptions) -> Result<(f32, FakeUtterance)> {
                unreachable!()
            }
        }

        let err_worker = SpeechWorker::spawn(|| FailingPrime { panic: false });
        let err = err_worker.ready().await.unwrap_err();
        assert!(err.to_string().contains("simulated Breeze load error"), "{err:#}");

        let panic_worker = SpeechWorker::spawn(|| FailingPrime { panic: true });
        let panic_err = panic_worker.ready().await.unwrap_err();
        assert!(
            panic_err.to_string().contains("initialization panicked"),
            "{panic_err:#}"
        );
    }
}
