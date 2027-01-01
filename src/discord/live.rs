//! `discord live`: the faculty's resident process, holding Discord's one
//! gateway session.
//!
//! The session ([`super::gateway`]) identifies, heartbeats and resumes across
//! reconnects, and everything the faculty keeps open rides on it. With intake
//! configured ([`super::intake`]) it reads text channels, and DMs to the bot,
//! into the discord collection, where orient finds them. With a voice channel
//! configured, a voice connection hangs off the same session (`voice`, built
//! with the `discord-voice` feature): the bot joins the channel through the
//! session and plays the say requests `discord say` publishes into the
//! discord collection for that channel ([`super::say`]); with
//! the `discord-hearing` feature and a model to hear with, it also hears the
//! channel, and what is said there goes into the collection through intake.
//! Who comes into and leaves the voice channel goes there too, with intake
//! running: the session holds every member's voice state, and
//! [`super::presence`] tells a join and a leave from the rest. Discord
//! refusing the message intents stops only messages: what is heard and who
//! comes and goes need none of them.
//!
//! The process runs until the gateway session ends for good, the speech model
//! cannot load or breaks, or it is asked to stop. Nothing else ends it:
//! gateway reconnects, lost voice connections, a say request that could not
//! be played and intake failures are all recovered from.

#[cfg(feature = "discord-voice")]
use super::voice;
use super::{
    gateway, intake,
    operations::{Discord, Rest},
    presence,
};
use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Default message posted in `--announce` when the voice connection is up.
pub const DEFAULT_GREETING: &str = "I'm in voice.";

/// What `discord live --voice-channel` answers in a build without voice.
#[cfg(not(feature = "discord-voice"))]
pub const NO_VOICE: &str =
    "voice is not built into this discord binary; build it with the discord-voice feature";

/// What `discord live --hear` answers in a build without hearing.
#[cfg(not(feature = "discord-hearing"))]
pub const NO_HEARING: &str = "hearing is not built into this discord binary; build it with the \
     discord-hearing feature";

/// What `discord live` answers when given nothing to run: only what this
/// build can run.
#[cfg(feature = "discord-voice")]
pub const NOTHING_TO_RUN: &str =
    "nothing to run: give --guild and --voice-channel to join a voice \
     channel, or --intake-channel or --intake-dms for intake";
#[cfg(not(feature = "discord-voice"))]
pub const NOTHING_TO_RUN: &str = "nothing to run: give --intake-channel or --intake-dms for intake";

/// How long queued intake work may take to finish at shutdown.
const INTAKE_DRAIN: Duration = Duration::from_secs(20);

/// Configuration for preparing a [`Live`] gateway session against an already-open
/// or CLI-selected [`crate::storage::Storage`]. Shared by standalone `discord live`
/// and in-process hosts such as `erlkonig-owner`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveOptions {
    pub state_dir: Option<PathBuf>,
    pub guild: Option<NonZeroU64>,
    pub voice_channel: Option<NonZeroU64>,
    pub announce: Option<NonZeroU64>,
    pub greeting: String,
    pub intake_channels: Vec<NonZeroU64>,
    pub intake_dms: bool,
    pub hear: bool,
    pub hear_voice_messages_from: Vec<NonZeroU64>,
    /// Explicit voice environment overrides (e.g. `FACULTIES_VOICE_BACKEND`,
    /// `FACULTIES_BREEZE_REFERENCE_WAV`, `FACULTIES_BREEZE_REFERENCE_TEXT`).
    /// Checked before process environment so in-process hosts never mutate `std::env`.
    pub voice_env: BTreeMap<String, String>,
    /// Override for Discord's gateway WebSocket URL (for deterministic offline
    /// integration tests; `None` uses Discord's production gateway).
    #[doc(hidden)]
    pub gateway_url: Option<String>,
}

impl Default for LiveOptions {
    fn default() -> Self {
        Self {
            state_dir: None,
            guild: None,
            voice_channel: None,
            announce: None,
            greeting: DEFAULT_GREETING.to_owned(),
            intake_channels: Vec::new(),
            intake_dms: false,
            hear: false,
            hear_voice_messages_from: Vec::new(),
            voice_env: BTreeMap::new(),
            gateway_url: None,
        }
    }
}

/// Validate options, preflight the Discord collection, resolve the bot token,
/// and assemble [`Live`] without touching the network or mutating process env.
pub fn prepare(
    storage: Option<crate::storage::Storage>,
    token_override: Option<String>,
    options: LiveOptions,
) -> Result<Live> {
    let LiveOptions {
        state_dir,
        guild,
        voice_channel,
        announce,
        greeting,
        intake_channels,
        intake_dms,
        hear,
        hear_voice_messages_from,
        voice_env,
        gateway_url,
    } = options;
    anyhow::ensure!(
        guild.is_some() == voice_channel.is_some(),
        "guild and voice_channel must be given together"
    );
    let voice = guild.zip(voice_channel);
    anyhow::ensure!(
        announce.is_none() || voice.is_some(),
        "announce requires guild and voice_channel"
    );
    anyhow::ensure!(
        !hear || voice.is_some(),
        "hear requires guild and voice_channel"
    );
    anyhow::ensure!(
        hear_voice_messages_from.is_empty() || hear,
        "hear_voice_messages_from requires hear"
    );
    #[cfg(not(feature = "discord-voice"))]
    {
        if voice.is_some() {
            bail!(NO_VOICE);
        }
        let _ = (announce, greeting, voice_env);
    }
    #[cfg(not(feature = "discord-hearing"))]
    if hear {
        bail!(NO_HEARING);
    }
    #[cfg(not(feature = "discord-hearing"))]
    let _ = hear_voice_messages_from;
    // What is heard is stored through intake, which hearing therefore runs.
    let wants_intake = !intake_channels.is_empty() || intake_dms || hear;
    if voice.is_none() && !wants_intake {
        bail!(NOTHING_TO_RUN);
    }
    if voice.is_some() || hear {
        if let Some(storage) = &storage {
            if storage.collection_routes().is_some() {
                anyhow::ensure!(
                    storage.models_collection().is_some(),
                    "discord live voice/hearing: the selected workspace has no models role"
                );
            }
        }
    }
    let state = StateDir::resolve(state_dir)?;
    // What was asked for or begun before now is judged by
    // `crate::discord::say_turn`, never blindly played.
    #[cfg(feature = "discord-voice")]
    let speaker_started = crate::discord::moment(crate::clock::now()?);
    // The voice plays the say requests of the discord collection and records
    // their outcomes there: it needs the pile, writable.
    #[cfg(feature = "discord-voice")]
    if voice.is_some() && storage.is_none() {
        bail!("the voice plays say requests from the pile; pass --pile or set PILE");
    }
    // One store for the life of the host, shared by intake and the voice,
    // rather than one pile open per message.
    let discord = storage
        .as_ref()
        .map(|storage| Discord::with_storage(storage.clone()));
    #[cfg(feature = "discord-voice")]
    if let (Some(_), Some(discord)) = (voice, &discord) {
        discord.preflight_write().context(
            "the voice records say request outcomes in the discord collection, which cannot be \
             written",
        )?;
    }
    let token = match token_override {
        Some(token) => {
            anyhow::ensure!(!token.is_empty(), "empty Discord token");
            token
        }
        None => {
            let discord = discord.as_ref().ok_or_else(|| {
                anyhow!(
                    "pile-backed Discord authentication needs --pile or PILE; existing callers may \
                     explicitly supply --token"
                )
            })?;
            discord.token()?.to_string()
        }
    };
    // Intake that cannot write is off, loudly, and a voice connection runs
    // either way; without one, nothing is left to run.
    let off = |reason: String| -> Result<Option<intake::Intake>> {
        if voice.is_none() {
            bail!("intake cannot run: {reason}");
        }
        eprintln!("[discord] intake is off: {reason}");
        Ok(None)
    };
    let intake = match (wants_intake, discord.clone()) {
        (false, _) => None,
        (true, None) => off("it needs a pile (--pile or PILE)".to_owned())?,
        (true, Some(discord)) => {
            let mut intake = intake::Intake::new(
                discord,
                Box::new(Rest::new(token.clone())),
                intake_channels,
                intake_dms,
                state.intake(),
                intake::floor_at(std::time::SystemTime::now()),
            );
            // The voice channel this session joins is the one it publishes,
            // so it applies that channel's exclusive voice periods.
            if let Some((_, channel)) = voice {
                intake.apply_exclusive_voice_in(channel);
            }
            match intake.preflight() {
                Ok(()) => Some(intake),
                Err(error) => off(format!(
                    "the discord collection cannot be written: {error:#}"
                ))?,
            }
        }
    };
    // The model is the pile's: hearing reads Voxtral out of its model
    // collection, so it needs the pile as much as intake does.
    #[cfg(feature = "discord-hearing")]
    let hearing = if hear {
        let storage = storage
            .as_ref()
            .ok_or_else(|| anyhow!("hearing needs a pile (--pile or PILE)"))?;
        Some(super::hearing::Config {
            ears: Default::default(),
            pile: storage.path().to_path_buf(),
            storage: Some(storage.clone()),
            unstored: state.intake().join(intake::UNSTORED_SPEECH),
            // Wired to intake by `live::run_until`.
            voice_messages: None,
            voice_messages_from: hear_voice_messages_from
                .iter()
                .map(|user| user.get())
                .collect(),
            activity: None,
            media_health: None,
        })
    } else {
        None
    };
    #[cfg(feature = "discord-voice")]
    let voice = match voice {
        Some((guild, channel)) => {
            let storage = storage
                .as_ref()
                .expect("the voice was refused without a pile");
            let sources = crate::voice::synthesis::ModelSources::from_settings(
                &voice_env,
                Some(storage.path()),
                Some(storage.clone()),
            );
            if let crate::voice::synthesis::ModelSources::Invalid(ref error) = sources {
                bail!("invalid speech configuration: {error}");
            }
            Some(voice::Config {
                guild,
                channel,
                announce,
                greeting,
                #[cfg(feature = "discord-hearing")]
                hearing,
                requests: super::say::SayQueue::new(
                    discord
                        .clone()
                        .expect("the voice was refused without a pile"),
                    channel,
                    speaker_started,
                ),
                sources,
                speech: None,
                activity: None,
                media_health: None,
            })
        }
        None => None,
    };
    Ok(Live {
        token,
        intake,
        #[cfg(feature = "discord-voice")]
        voice,
        voice_activity: None,
        media_health: None,
        room: None,
        gateway_url,
    })
}

/// The state directory of `discord live`: `intake/` is intake's (where each
/// channel's intake begins, and what could not be stored). Speech is not
/// here: say requests and their outcomes are records of the discord
/// collection. A `say/`, `said/` or `failed/` left by an older build is
/// neither read nor removed.
#[derive(Clone, Debug)]
pub struct StateDir {
    root: PathBuf,
}

impl StateDir {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The given directory, or else the default one per user:
    /// `$XDG_DATA_HOME/faculties/discord`, or
    /// `~/.local/share/faculties/discord` without XDG_DATA_HOME.
    pub fn resolve(given: Option<PathBuf>) -> Result<Self> {
        match given {
            Some(root) => Ok(Self::new(root)),
            None => default_root(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
                .map(Self::new),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where intake keeps the floor each channel's intake begins at.
    pub fn intake(&self) -> PathBuf {
        self.root.join("intake")
    }
}

/// The default state directory under the XDG data home. A relative
/// XDG_DATA_HOME is ignored, as the XDG base directory specification asks;
/// with neither variable usable there is no default, rather than one relative
/// to wherever the process happens to run.
fn default_root(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    let absolute = |value: Option<OsString>| value.map(PathBuf::from).filter(|p| p.is_absolute());
    let data = match (absolute(xdg_data_home), absolute(home)) {
        (Some(data), _) => data,
        (None, Some(home)) => home.join(".local/share"),
        (None, None) => bail!(
            "no default state directory: neither XDG_DATA_HOME nor HOME is an absolute \
             path; pass --state-dir or set DISCORD_STATE_DIR"
        ),
    };
    Ok(data.join("faculties/discord"))
}

/// Shared lock-free activity signal emitted by an in-process [`Live`] session
/// so co-resident background GPU workers (such as in-node WeMM upkeep) can
/// cooperatively yield while Discord voice is active or recently active.
#[derive(Debug, Default)]
pub struct VoiceActivity {
    present: AtomicBool,
    gpu_active: AtomicUsize,
    last_activity_ms: AtomicU64,
}

/// RAII guard marking an active Discord voice GPU operation (speech synthesis
/// or utterance/voice-message transcription). Updates `last_activity_ms` on
/// both entry and exit so the quiet window begins after the operation finishes.
pub struct VoiceActivityGuard<'a> {
    activity: &'a VoiceActivity,
}

impl Drop for VoiceActivityGuard<'_> {
    fn drop(&mut self) {
        self.activity.note_activity_now();
        self.activity.gpu_active.fetch_sub(1, Ordering::AcqRel);
    }
}

impl VoiceActivity {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record whether any non-bot member is currently in the tracked voice channel.
    pub fn set_present(&self, present: bool, now_ms: u64) {
        let was_present = self.present.swap(present, Ordering::AcqRel);
        if present || was_present {
            self.note_activity_at(now_ms);
        }
    }

    /// Record voice activity at `now_ms` (Unix epoch milliseconds).
    pub fn note_activity_at(&self, now_ms: u64) {
        self.last_activity_ms.fetch_max(now_ms, Ordering::AcqRel);
    }

    /// Record voice activity at the current wall-clock time.
    pub fn note_activity_now(&self) {
        self.note_activity_at(unix_ms(std::time::SystemTime::now()));
    }

    /// Mark the start of an active GPU voice operation (synthesis or transcription).
    pub fn begin_gpu_work(&self) -> VoiceActivityGuard<'_> {
        self.gpu_active.fetch_add(1, Ordering::AcqRel);
        self.note_activity_now();
        VoiceActivityGuard { activity: self }
    }

    /// Whether any non-bot user is currently in the tracked voice channel.
    pub fn is_present(&self) -> bool {
        self.present.load(Ordering::Acquire)
    }

    /// Whether speech synthesis or voice transcription is currently running on the GPU.
    pub fn is_gpu_active(&self) -> bool {
        self.gpu_active.load(Ordering::Acquire) > 0
    }

    /// If background GPU upkeep should defer for Discord voice, returns the
    /// remaining duration to wait before checking again (`None` when quiet).
    pub fn next_quiet_after(&self, quiet: Duration) -> Option<Duration> {
        self.next_quiet_after_at(unix_ms(std::time::SystemTime::now()), quiet)
    }

    /// Deterministic version of [`Self::next_quiet_after`] at `now_ms`.
    pub fn next_quiet_after_at(&self, now_ms: u64, quiet: Duration) -> Option<Duration> {
        if self.is_present() || self.is_gpu_active() {
            return Some(Duration::from_secs(3));
        }
        let quiet_ms = u64::try_from(quiet.as_millis()).unwrap_or(u64::MAX);
        if quiet_ms == 0 {
            return None;
        }
        let last = self.last_activity_ms.load(Ordering::Acquire);
        if last == 0 {
            return None;
        }
        let elapsed = now_ms.saturating_sub(last);
        (elapsed < quiet_ms).then(|| Duration::from_millis(quiet_ms - elapsed))
    }

    /// Whether Discord voice is currently active or within `quiet` of its last activity.
    pub fn is_busy(&self, quiet: Duration) -> bool {
        self.next_quiet_after(quiet).is_some()
    }
}

/// Lifecycle state of one Discord media worker (speech or hearing).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MediaWorkerState {
    #[default]
    Disabled,
    Loading,
    Ready {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    Failed {
        error: String,
    },
}

impl MediaWorkerState {
    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Failed { error } => Some(error.as_str()),
            _ => None,
        }
    }
}

/// Snapshot of the Discord speech and hearing worker health.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MediaHealthSnapshot {
    pub speech: MediaWorkerState,
    pub hearing: MediaWorkerState,
}

impl MediaHealthSnapshot {
    pub fn any_failed(&self) -> bool {
        self.speech.is_failed() || self.hearing.is_failed()
    }
}

/// Shared real-time health of the Discord speech and hearing workers so
/// embedding hosts (such as `erlkonig-owner`) can surface real model load and
/// worker termination outcomes without parsing stderr logs.
#[derive(Debug)]
pub struct MediaHealth {
    tx: tokio::sync::watch::Sender<MediaHealthSnapshot>,
}

impl Default for MediaHealth {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaHealth {
    pub fn new() -> Self {
        let (tx, _) = tokio::sync::watch::channel(MediaHealthSnapshot::default());
        Self { tx }
    }

    pub fn snapshot(&self) -> MediaHealthSnapshot {
        self.tx.borrow().clone()
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<MediaHealthSnapshot> {
        self.tx.subscribe()
    }

    pub fn set_speech(&self, state: MediaWorkerState) {
        self.tx.send_modify(|s| s.speech = state);
    }

    pub fn set_hearing(&self, state: MediaWorkerState) {
        self.tx.send_modify(|s| s.hearing = state);
    }
}

/// Record a voice task termination into `media_health`. Returns `None` when
/// text `has_intake` is true so the enclosing gateway/intake session stays
/// online on a voice fault, or `Some(error)` when voice was the only service.
pub(crate) fn handle_voice_task_exit(
    ended: std::result::Result<Result<()>, tokio::task::JoinError>,
    media_health: Option<&MediaHealth>,
    has_intake: bool,
) -> Option<anyhow::Error> {
    let error = match ended {
        Ok(Ok(())) => anyhow!("the voice connection stopped"),
        Ok(Err(error)) => error,
        Err(error) => anyhow!("the voice connection's task stopped: {error}"),
    };
    if let Some(health) = media_health {
        let snap = health.snapshot();
        if !snap.speech.is_failed() {
            health.set_speech(MediaWorkerState::Failed {
                error: format!("{error:#}"),
            });
        }
        if matches!(
            snap.hearing,
            MediaWorkerState::Loading | MediaWorkerState::Ready { .. }
        ) {
            health.set_hearing(MediaWorkerState::Failed {
                error: format!("voice worker stopped: {error:#}"),
            });
        }
    }
    if has_intake {
        eprintln!("[discord] voice worker stopped ({error:#}); keeping text intake running");
        None
    } else {
        Some(error)
    }
}

/// What the resident process holds on the gateway session.
pub struct Live {
    pub token: String,
    /// Text channels and DMs read into the discord collection, when configured.
    pub intake: Option<intake::Intake>,
    /// The voice connection, when a voice channel is configured.
    #[cfg(feature = "discord-voice")]
    pub voice: Option<voice::Config>,
    /// Optional shared voice activity signal for co-resident background GPU workers.
    pub voice_activity: Option<Arc<VoiceActivity>>,
    /// Optional shared speech/hearing worker health signal for embedding hosts.
    pub media_health: Option<Arc<MediaHealth>>,
    /// A room that speaks with the voice channel's speech worker, through its
    /// body ([`super::room`]); it needs the voice.
    pub room: Option<super::room::RoomSpeaker>,
    /// Override for Discord's gateway WebSocket URL (`None` uses Discord's production gateway).
    #[doc(hidden)]
    pub gateway_url: Option<String>,
}

impl Live {
    /// Whether both prepared listeners will use the same Voxtral worker.
    pub fn shares_hearing_with(&self, room: &crate::hear::room::live::RoomHearingSession) -> bool {
        #[cfg(feature = "discord-hearing")]
        if let Some(hearing) = self.voice.as_ref().and_then(|v| v.hearing.as_ref()) {
            return room.options.transcribe && room.ears.same_worker(&hearing.ears);
        }
        let _ = room;
        false
    }

    /// Connect prepared listeners before either starts. Share only the model,
    /// never a workspace, speaker bank, audio queue or transcript destination.
    pub fn share_hearing(
        &self,
        room: &mut crate::hear::room::live::RoomHearingSession,
    ) -> Result<()> {
        #[cfg(feature = "discord-hearing")]
        if let Some(hearing) = self.voice.as_ref().and_then(|v| v.hearing.as_ref()) {
            if room.options.transcribe {
                let models = hearing.storage.as_ref().and_then(|s| s.models_collection());
                anyhow::ensure!(
                    models.is_some() && models == room.storage.models_collection(),
                    "room and Discord hearing must select the same Models collection"
                );
                room.ears = hearing.ears.clone();
            }
        }
        #[cfg(not(feature = "discord-hearing"))]
        let _ = room;
        Ok(())
    }

    /// Attach a shared [`VoiceActivity`] signal to observe presence, hearing,
    /// and speech playback inside the same process.
    pub fn with_voice_activity(mut self, activity: Arc<VoiceActivity>) -> Self {
        self.voice_activity = Some(activity);
        self
    }

    /// Attach a shared [`MediaHealth`] handle to observe speech and hearing
    /// worker lifecycle transitions inside the same process.
    pub fn with_media_health(mut self, health: Arc<MediaHealth>) -> Self {
        self.media_health = Some(health);
        self
    }

    /// An empty session with neither intake nor voice (causes [`run_until`] to
    /// return an immediate error; useful for testing fatal-exit handling across
    /// feature configurations).
    #[doc(hidden)]
    pub fn empty(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            intake: None,
            #[cfg(feature = "discord-voice")]
            voice: None,
            voice_activity: None,
            media_health: None,
            room: None,
            gateway_url: None,
        }
    }

    /// Speak `room`'s say requests through its body, with the voice channel's
    /// one speech worker: the room and the call queue on the same model.
    pub fn with_room(mut self, room: super::room::RoomSpeaker) -> Self {
        self.room = Some(room);
        self
    }
}

/// A part of the process that runs beside the gateway session as a task of
/// its own (the voice connection): it is handed every dispatch, in order, and
/// winds down once they stop coming.
pub struct Beside {
    pub dispatches: mpsc::UnboundedSender<Value>,
    pub task: tokio::task::JoinHandle<Result<()>>,
}

/// Run the session until the gateway session ends for good, the voice
/// connection's task ends, or the process receives SIGINT/SIGTERM.
pub async fn run(live: Live) -> Result<()> {
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("listen for SIGTERM")?;
    let stop = async move {
        #[cfg(unix)]
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    };
    run_until(live, stop).await
}

/// Run the session until the gateway session ends for good, the voice
/// connection's task ends, or `stop` resolves.
pub async fn run_until(live: Live, stop: impl Future<Output = ()>) -> Result<()> {
    // Idempotent: ensures library embedders (such as `erlkonig-owner`) have
    // the single process-wide rustls CryptoProvider installed before
    // tokio-tungstenite or songbird touch TLS.
    crate::tls::install_default_provider();
    let wanted = live.intake.as_ref().map_or(0, intake::Intake::intents);
    #[cfg(feature = "discord-voice")]
    let voiced = live.voice.is_some();
    #[cfg(not(feature = "discord-voice"))]
    let voiced = false;
    // A voice connection needs voice's intents and goes on without intake's
    // if Discord refuses them; without one, intake's are all the session is
    // for.
    let (intents, optional) = if voiced {
        (gateway::VOICE_INTENTS, wanted)
    } else {
        (wanted, 0)
    };
    anyhow::ensure!(
        intents != 0,
        "nothing to run: no voice channel and no intake"
    );
    // The voice messages intake stores, of the users hearing was given,
    // go to be heard by the voice channel's transcriber; given nobody, none
    // do.
    #[cfg(feature = "discord-voice")]
    let mut live = live;
    #[cfg(feature = "discord-hearing")]
    if let (Some(intake), Some(hearing)) = (
        live.intake.as_mut(),
        live.voice.as_mut().and_then(|voice| voice.hearing.as_mut()),
    ) {
        if !hearing.voice_messages_from.is_empty() {
            let (post, voice_messages) = std::sync::mpsc::channel();
            intake.hear_voice_messages(post, hearing.voice_messages_from.clone());
            hearing.voice_messages = Some(voice_messages);
        }
    }
    // Intake's first backfill follows the session's first READY, after the
    // bot's own account is recorded, so that its earlier messages are known
    // as its own the moment they are stored.
    let mut intake = live.intake.map(intake::start);
    let mut discord = gateway::start(gateway::Config {
        token: live.token.clone(),
        intents,
        optional,
        gateway: live
            .gateway_url
            .unwrap_or_else(|| gateway::GATEWAY.to_owned()),
        backoff: gateway::BACKOFF,
    });
    // Who is in the voice channel, to tell joins and leaves apart.
    let voice_activity = live.voice_activity.clone();
    let media_health = live.media_health.clone();
    #[cfg(feature = "discord-voice")]
    let mut members = live
        .voice
        .as_ref()
        .map(|config| presence::Members::new(config.guild, config.channel));
    #[cfg(not(feature = "discord-voice"))]
    let mut members: Option<presence::Members> = None;
    // A room speaks with the voice channel's speech worker: started here,
    // once, and handed to both.
    #[cfg(feature = "discord-voice")]
    let mut room_task = match (live.room.take(), live.voice.as_mut()) {
        (Some(room), Some(config)) => {
            let speech = config
                .speech
                .get_or_insert_with(|| {
                    crate::voice::worker::SpeechWorker::start(config.sources.clone())
                })
                .clone();
            Some(super::room::start(
                room,
                speech,
                super::moment(crate::clock::now()?),
            ))
        }
        (Some(_), None) => {
            bail!("a room speaks with the voice channel's speech: configure the voice too")
        }
        (None, _) => None,
    };
    #[cfg(not(feature = "discord-voice"))]
    if live.room.is_some() {
        bail!(NO_VOICE);
    }
    #[cfg(not(feature = "discord-voice"))]
    let mut room_task: Option<tokio::task::JoinHandle<Result<()>>> = None;
    #[cfg(feature = "discord-voice")]
    let mut voice_task = live.voice.map(|mut config| {
        if let Some(activity) = &voice_activity {
            config.activity = Some(Arc::clone(activity));
            #[cfg(feature = "discord-hearing")]
            if let Some(hearing) = config.hearing.as_mut() {
                hearing.activity = Some(Arc::clone(activity));
            }
        }
        if let Some(health) = &media_health {
            config.media_health = Some(Arc::clone(health));
            #[cfg(feature = "discord-hearing")]
            if let Some(hearing) = config.hearing.as_mut() {
                hearing.media_health = Some(Arc::clone(health));
            }
        }
        // What is heard is stored through intake.
        #[cfg(feature = "discord-hearing")]
        let hears = config.hearing.is_some();
        #[cfg(not(feature = "discord-hearing"))]
        let hears = false;
        let heard = hears
            .then(|| intake.as_ref().and_then(intake::Worker::inbox))
            .flatten();
        voice::start(config, live.token.clone(), discord.commands.clone(), heard)
    });
    #[cfg(not(feature = "discord-voice"))]
    let mut voice_task: Option<Beside> = None;

    tokio::pin!(stop);
    let outcome = loop {
        tokio::select! {
            ended = &mut discord.task => {
                break match ended {
                    Ok(Ok(())) => Err(anyhow!("the gateway session ended")),
                    Ok(Err(error)) => Err(error.context("the gateway session failed")),
                    Err(error) => Err(anyhow!("the gateway task stopped: {error}")),
                };
            }
            ended = room_finished(&mut room_task) => {
                room_task = None;
                break match ended {
                    Ok(Ok(())) => Err(anyhow!("the room speaker stopped")),
                    Ok(Err(error)) => Err(error.context("the room speaker failed")),
                    Err(error) => Err(anyhow!("the room speaker's task stopped: {error}")),
                };
            }
            ended = finished(&mut voice_task) => {
                // Its task is over: nothing is left to wait for at shutdown.
                voice_task = None;
                if let Some(error) =
                    handle_voice_task_exit(ended, media_health.as_deref(), intake.is_some())
                {
                    break Err(error);
                }
            }
            Some(event) = discord.events.recv() => {
                let now_ms = unix_ms(std::time::SystemTime::now());
                if let Some(worker) = &mut intake {
                    to_intake(worker, members.as_mut(), &event, now_ms);
                } else if let (gateway::Event::Dispatch(dispatch), Some(members)) =
                    (&event, members.as_mut())
                {
                    let _ = members.observe(dispatch, now_ms);
                }
                if let (Some(activity), Some(members)) = (&voice_activity, &members) {
                    activity.set_present(members.any_present(), now_ms);
                }
                if let (gateway::Event::Dispatch(dispatch), Some(beside)) = (event, &voice_task) {
                    let _ = beside.dispatches.send(dispatch);
                }
            }
            _ = &mut stop => break Ok(()),
        }
    };
    if let Some(room) = room_task.take() {
        room.abort();
    }
    // The bot leaves the voice channel once its dispatches stop coming.
    if let Some(beside) = voice_task.take() {
        drop(beside.dispatches);
        let _ = beside.task.await;
    }
    if let Some(worker) = intake {
        worker.stop(INTAKE_DRAIN).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(discord.commands);
    discord.task.abort();
    outcome
}

/// Resolves when the task beside the session ends; never while there is none.
async fn finished(
    beside: &mut Option<Beside>,
) -> std::result::Result<Result<()>, tokio::task::JoinError> {
    match beside {
        Some(beside) => (&mut beside.task).await,
        None => std::future::pending().await,
    }
}

async fn room_finished(
    task: &mut Option<tokio::task::JoinHandle<Result<()>>>,
) -> std::result::Result<Result<()>, tokio::task::JoinError> {
    match task {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

/// Milliseconds since the Unix epoch at `time`.
fn unix_ms(time: std::time::SystemTime) -> u64 {
    time.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Hand intake its share of a gateway event: what [`route`] takes of a
/// dispatch, and who comes into or leaves the voice channel by it, as
/// `members` tells (seen at `now_ms`). Discord refusing the message intents
/// stops messages and nothing else. It refuses them only to a session that
/// also holds a voice connection, the one place they are optional, and
/// everything intake stores of the voice channel, who comes and goes and
/// what is heard, needs none of them.
fn to_intake(
    worker: &mut intake::Worker,
    members: Option<&mut presence::Members>,
    event: &gateway::Event,
    now_ms: u64,
) {
    match event {
        gateway::Event::Refused(_) => {
            eprintln!(
                "[discord] message intake is off: Discord refused the message intents; who \
                 comes into and leaves the voice channel, and what is heard there, is still \
                 stored"
            );
            worker.send(intake::Work::NoMessages);
        }
        gateway::Event::Dispatch(dispatch) => {
            route(worker, dispatch);
            if let Some(members) = members {
                for change in members.observe(dispatch, now_ms) {
                    worker.send(intake::Work::Presence(change));
                }
            }
        }
    }
}

/// Hand what intake needs of a dispatch to it: messages, the bot's own user
/// id, and a backfill after every READY (the first one is the backfill on
/// start) and RESUMED.
fn route(worker: &mut intake::Worker, dispatch: &Value) {
    match dispatch["t"].as_str() {
        Some("MESSAGE_CREATE") => worker.send(intake::Work::Message(dispatch["d"].clone())),
        Some("MESSAGE_UPDATE") => worker.send(intake::Work::Update(dispatch["d"].clone())),
        Some("READY") => {
            if let Some(user) = dispatch["d"]["user"]["id"].as_str() {
                worker.send(intake::Work::Account(user.to_owned()));
            }
            worker.send(intake::Work::Backfill);
        }
        Some("RESUMED") => worker.send(intake::Work::Backfill),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn intake_hears_messages_the_bot_account_and_a_backfill_per_session() {
        let (sender, inbox) = std::sync::mpsc::channel();
        let mut worker = intake::Worker::from_sender(sender);
        for dispatch in [
            json!({"t": "READY", "d": {"user": {"id": "42"}}}),
            json!({"t": "MESSAGE_CREATE", "d": {"id": "1"}}),
            json!({"t": "MESSAGE_UPDATE", "d": {"id": "1"}}),
            json!({"t": "MESSAGE_DELETE", "d": {"id": "1"}}),
            json!({"t": "VOICE_STATE_UPDATE", "d": {}}),
            json!({"t": "RESUMED", "d": {}}),
        ] {
            route(&mut worker, &dispatch);
        }
        let routed: Vec<String> = inbox.try_iter().map(described).collect();
        assert_eq!(
            routed,
            [
                "account 42",
                "backfill",
                "message \"1\"",
                "update \"1\"",
                "backfill"
            ]
        );
    }

    /// Work handed to intake, as a test compares it.
    fn described(work: intake::Work) -> String {
        match work {
            intake::Work::Message(message) => format!("message {}", message["id"]),
            intake::Work::Update(message) => format!("update {}", message["id"]),
            intake::Work::Account(user) => format!("account {user}"),
            intake::Work::Backfill => "backfill".to_owned(),
            intake::Work::Utterance(_) => "utterance".to_owned(),
            intake::Work::Sentence(_) => "sentence".to_owned(),
            intake::Work::Presence(change) => {
                format!(
                    "{} {} {}",
                    change.user,
                    change.presence.verb(),
                    change.channel
                )
            }
            intake::Work::NoMessages => "no messages".to_owned(),
            intake::Work::ExclusiveTick => "exclusive tick".to_owned(),
            intake::Work::Capturing => "hearing ready".to_owned(),
        }
    }

    /// Discord refusing the message intents stops messages, and never who
    /// comes into and leaves the voice channel, which needs none of them:
    /// intake stays for that, whether or not the channel is heard.
    #[test]
    fn who_comes_and_goes_is_still_stored_once_the_message_intents_are_refused() {
        use std::num::NonZeroU64;
        let (sender, inbox) = std::sync::mpsc::channel();
        let mut worker = intake::Worker::from_sender(sender);
        let mut members =
            presence::Members::new(NonZeroU64::new(300).unwrap(), NonZeroU64::new(201).unwrap());
        for event in [
            gateway::Event::Refused(4014),
            gateway::Event::Dispatch(json!({"t": "READY", "d": {"user": {"id": "900"}}})),
            gateway::Event::Dispatch(json!({"t": "GUILD_CREATE", "d": {
                "id": "300",
                "voice_states": [{"user_id": "900", "channel_id": "201", "session_id": "b"}],
            }})),
            gateway::Event::Dispatch(json!({"t": "VOICE_STATE_UPDATE", "d": {
                "guild_id": "300", "channel_id": "201", "user_id": "400", "session_id": "s",
            }})),
        ] {
            to_intake(&mut worker, Some(&mut members), &event, 7);
        }
        let routed: Vec<String> = inbox.try_iter().map(described).collect();
        assert_eq!(
            routed,
            ["no messages", "account 900", "backfill", "400 joined 201"]
        );
    }

    #[test]
    fn the_default_state_directory_follows_xdg_and_is_never_relative() {
        let os = |value: &str| Some(OsString::from(value));
        let under = |root: &str| PathBuf::from(root).join("faculties/discord");
        assert_eq!(
            default_root(os("/data"), os("/home/u")).unwrap(),
            under("/data")
        );
        assert_eq!(
            default_root(None, os("/home/u")).unwrap(),
            under("/home/u/.local/share")
        );
        // A relative XDG_DATA_HOME is ignored; a relative or missing HOME
        // leaves no default.
        assert_eq!(
            default_root(os("data"), os("/home/u")).unwrap(),
            under("/home/u/.local/share")
        );
        assert!(default_root(None, None).is_err());
        assert!(default_root(os(""), os("home")).is_err());
        // A given directory is taken as it is.
        let given = StateDir::resolve(Some(PathBuf::from("/s"))).unwrap();
        assert_eq!(given.intake(), PathBuf::from("/s/intake"));
    }

    #[test]
    fn prepare_uses_workspace_shared_storage_and_validates_routes() {
        use crate::schemas::{config::config, models, workspace as attrs};
        use triblespace::core::collection::CollectionStoreExt;
        use triblespace::core::metadata;
        use triblespace::core::repo::StorageClose;
        use triblespace::prelude::*;

        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("node.pile");
        let key_path = dir.path().join("node.key");
        std::fs::File::create(&pile_path).unwrap();
        crate::storage::initialize_signer(&pile_path, Some(&key_path)).unwrap();
        let base = crate::storage::Storage::new(pile_path.clone(), Some(key_path.clone()));
        let routes = base
            .with_pile(|store, signer| {
                let policy = crate::collection_names::private_policy(signer.verifying_key());
                let discord = store
                    .collection("workspace discord", policy.clone())?
                    .handle();
                let secrets = store
                    .collection("workspace secrets", policy.clone())?
                    .handle();
                let models_handle = store.collection("workspace models", policy)?.handle();
                Ok(BTreeMap::from([
                    (crate::schemas::discord::DEFAULT_SCOPE_ID, discord),
                    (crate::secrets::DEFAULT_SCOPE_ID, secrets),
                    (models::COLLECTION_SCOPE_ID, models_handle),
                ]))
            })
            .unwrap();
        let routed = base.clone().with_collections(routes.clone());
        let secret = crate::secrets::Secrets::with_storage(routed.clone())
            .add("bot", b"synthetic-in-process-token")
            .unwrap();
        Discord::with_storage(routed.clone())
            .auth_set(secret)
            .unwrap();

        let revision = genid();
        let anchor = genid().id;
        let mut route_facts = Fragment::empty();
        for (role, root) in &routes {
            route_facts += entity! { config::anchor: *role, config::selects: *root };
        }
        let signer_vk = base
            .with_pile(|store, signer| {
                let cfg = store.collection(
                    crate::config::COLLECTION_NAME,
                    crate::collection_names::private_policy(signer.verifying_key()),
                )?;
                store.commit(
                    cfg,
                    signer,
                    entity! { &revision @
                        metadata::tag: attrs::WORKSPACE, config::anchor: anchor,
                        attrs::enrolled: true, metadata::name: "Synthetic",
                        attrs::workspace_route*: route_facts,
                    },
                )?;
                Ok(signer.verifying_key())
            })
            .unwrap();

        let opened = crate::storage::open_pile_strict_as(&pile_path, signer_vk).unwrap();
        let shared_pile = crate::storage::SharedPile::new(opened);
        let shared = crate::storage::Storage::shared_from_pile(
            pile_path.clone(),
            Some(key_path.clone()),
            shared_pile.clone(),
            signer_vk,
        );
        let pinned = shared.clone().with_workspace(
            crate::workspace::Workspace {
                id: revision.id,
                anchor,
                label: "Synthetic".to_owned(),
                routes: routes.clone(),
            },
            signer_vk,
        );

        let prepared = prepare(
            Some(pinned.clone()),
            None,
            LiveOptions {
                state_dir: Some(dir.path().join("discord-state")),
                intake_channels: vec![NonZeroU64::new(100000000000000001).unwrap()],
                intake_dms: true,
                ..LiveOptions::default()
            },
        )
        .unwrap();
        assert_eq!(prepared.token, "synthetic-in-process-token");
        assert!(prepared.intake.is_some());

        // Missing models role must fail loudly when voice is requested (under discord-voice).
        #[cfg(feature = "discord-voice")]
        {
            let mut routes_no_models = routes.clone();
            routes_no_models.remove(&models::COLLECTION_SCOPE_ID);
            let pinned_no_models = shared.clone().with_workspace(
                crate::workspace::Workspace {
                    id: revision.id,
                    anchor,
                    label: "Synthetic".to_owned(),
                    routes: routes_no_models.clone(),
                },
                signer_vk,
            );
            let err = prepare(
                Some(pinned_no_models),
                None,
                LiveOptions {
                    state_dir: Some(dir.path().join("discord-state")),
                    guild: Some(NonZeroU64::new(100000000000000002).unwrap()),
                    voice_channel: Some(NonZeroU64::new(100000000000000003).unwrap()),
                    ..LiveOptions::default()
                },
            )
            .err()
            .expect("missing models role must fail");
            assert!(format!("{err:#}").contains("no models role"), "{err:#}");

            // Host-local models collection satisfies voice/hearing without mutating
            // Workspace.routes, even when the Config revision omits the models role.
            let rev_no_models = genid();
            let anchor_no_models = genid().id;
            let mut routes_no_models_facts = Fragment::empty();
            for (role, root) in &routes_no_models {
                routes_no_models_facts += entity! { config::anchor: *role, config::selects: *root };
            }
            base.with_pile(|store, signer| {
                let cfg = store.collection(
                    crate::config::COLLECTION_NAME,
                    crate::collection_names::private_policy(signer.verifying_key()),
                )?;
                store.commit(
                    cfg,
                    signer,
                    entity! { &rev_no_models @
                        metadata::tag: attrs::WORKSPACE,
                        config::anchor: anchor_no_models,
                        attrs::enrolled: true,
                        metadata::name: "SyntheticNoModels",
                        attrs::workspace_route*: routes_no_models_facts,
                    },
                )?;
                Ok(())
            })
            .unwrap();
            let pinned_host_models = shared
                .clone()
                .with_host_models_collection(routes[&models::COLLECTION_SCOPE_ID])
                .with_workspace(
                    crate::workspace::Workspace {
                        id: rev_no_models.id,
                        anchor: anchor_no_models,
                        label: "SyntheticNoModels".to_owned(),
                        routes: routes_no_models,
                    },
                    signer_vk,
                );
            let prepared_voice = prepare(
                Some(pinned_host_models),
                None,
                LiveOptions {
                    state_dir: Some(dir.path().join("discord-state")),
                    guild: Some(NonZeroU64::new(100000000000000002).unwrap()),
                    voice_channel: Some(NonZeroU64::new(100000000000000003).unwrap()),
                    ..LiveOptions::default()
                },
            )
            .expect(
                "host_models_collection must satisfy voice/hearing and pass workspace validation",
            );
            assert!(prepared_voice.voice.is_some());
        }

        // Unpaired guild/voice_channel must fail cleanly in every feature set.
        assert!(prepare(
            Some(pinned),
            None,
            LiveOptions {
                state_dir: Some(dir.path().join("discord-state")),
                guild: Some(NonZeroU64::new(100000000000000002).unwrap()),
                ..LiveOptions::default()
            },
        )
        .is_err());

        shared.close().unwrap();
        shared_pile.close().unwrap();
    }

    #[test]
    fn install_default_provider_sets_rustls_crypto_provider_for_gateway() {
        crate::tls::install_default_provider();
        assert!(
            rustls::crypto::CryptoProvider::get_default().is_some(),
            "rustls process-default CryptoProvider must be installed"
        );
    }

    #[test]
    fn voice_activity_tracks_presence_gpu_work_and_quiet_window() {
        let activity = VoiceActivity::new();
        let quiet = Duration::from_secs(600);
        // Fresh state with no activity is quiet immediately.
        assert_eq!(activity.next_quiet_after_at(1_000_000, quiet), None);
        assert!(!activity.is_present());
        assert!(!activity.is_gpu_active());

        // User joins voice channel -> busy while present.
        activity.set_present(true, 1_000_000);
        assert!(activity.is_present());
        assert_eq!(
            activity.next_quiet_after_at(1_100_000, quiet),
            Some(Duration::from_secs(3))
        );

        // User leaves at 1_200_000 -> quiet cooldown counts from departure.
        activity.set_present(false, 1_200_000);
        assert!(!activity.is_present());
        assert_eq!(
            activity.next_quiet_after_at(1_500_000, quiet),
            Some(Duration::from_secs(300))
        );
        // Once quiet window expires, upkeep may resume.
        assert_eq!(activity.next_quiet_after_at(1_800_000, quiet), None);

        // Zero quiet window yields only while someone is present or GPU work is in flight.
        activity.note_activity_at(1_900_000);
        assert_eq!(
            activity.next_quiet_after_at(1_900_100, Duration::ZERO),
            None
        );
        {
            let _guard = activity.begin_gpu_work();
            assert!(activity.is_gpu_active());
            assert_eq!(
                activity.next_quiet_after_at(1_900_100, Duration::ZERO),
                Some(Duration::from_secs(3))
            );
        }
        assert!(!activity.is_gpu_active());
        assert_eq!(
            activity.next_quiet_after_at(1_900_100, Duration::ZERO),
            None
        );
    }

    #[test]
    fn presence_any_present_survives_ready_until_guild_create() {
        let guild = NonZeroU64::new(100).unwrap();
        let channel = NonZeroU64::new(200).unwrap();
        let mut members = presence::Members::new(guild, channel);
        assert!(!members.any_present());
        members.observe(&json!({"t": "READY", "d": {"user": {"id": "1"}}}), 1000);
        members.observe(
            &json!({
                "t": "GUILD_CREATE",
                "d": {
                    "id": "100",
                    "voice_states": [{"user_id": "42", "channel_id": "200", "session_id": "s1"}]
                }
            }),
            2000,
        );
        assert!(members.any_present());
        // Session reconnect READY moves present -> remembered: still reports present.
        members.observe(&json!({"t": "READY", "d": {"user": {"id": "1"}}}), 3000);
        assert!(members.any_present());
        // GUILD_CREATE with empty voice_states clears presence.
        members.observe(
            &json!({"t": "GUILD_CREATE", "d": {"id": "100", "voice_states": []}}),
            4000,
        );
        assert!(!members.any_present());
    }

    #[test]
    fn voice_fault_marks_media_failed_and_preserves_text_intake() {
        let health = MediaHealth::new();
        health.set_speech(MediaWorkerState::Ready { detail: None });
        health.set_hearing(MediaWorkerState::Ready {
            detail: Some("loaded".to_owned()),
        });

        // With text intake active, voice fault keeps session running and records both states.
        let fatal = handle_voice_task_exit(
            Ok(Err(anyhow!("CUDA_ERROR_OUT_OF_MEMORY"))),
            Some(&health),
            true,
        );
        assert!(
            fatal.is_none(),
            "text intake must stay online on voice fault"
        );
        let snap = health.snapshot();
        assert!(
            matches!(&snap.speech, MediaWorkerState::Failed { error } if error.contains("CUDA_ERROR_OUT_OF_MEMORY")),
            "{snap:?}"
        );
        assert!(
            matches!(&snap.hearing, MediaWorkerState::Failed { error } if error.contains("voice worker stopped")),
            "{snap:?}"
        );

        // Without text intake, voice fault ends the session fatally.
        let health2 = MediaHealth::new();
        let fatal2 =
            handle_voice_task_exit(Ok(Err(anyhow!("voice failed"))), Some(&health2), false);
        assert!(fatal2.is_some());
        assert!(health2.snapshot().speech.is_failed());
    }
}
