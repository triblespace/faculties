//! Resident room hearing. Transport reconnects retain models, never an old floor.
use super::*;
use crate::storage::Storage;
use anyhow::{bail, ensure, Context, Result};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use triblespace::prelude::Id;

pub const NO_ROOM_HEARING: &str = "room hearing requires the discord-hearing feature";
#[derive(Clone, Debug)]
pub enum RoomHearingModelSource {
    CollectionRoot(Id),
    PilePath(PathBuf),
}
#[derive(Clone, Debug)]
pub struct RoomHearingOptions {
    /// Where the room's microphone frames come from.
    pub mic: RoomMicSource,
    pub from: String,
    pub to: String,
    pub header: String,
    pub flush_notes_on_end: bool,
    pub addressing: RoomAddressingConfig,
    pub transcribe: bool,
    pub silero_vad: RoomHearingModelSource,
    pub campplus: RoomHearingModelSource,
    pub overlap: Option<RoomHearingModelSource>,
    pub min_guest_enroll_dur_s: f32,
    pub reconnect_backoff_ms: u64,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RoomHearingState {
    #[default]
    Disabled,
    Starting,
    Listening,
    Reconnecting,
    Failed,
    Stopped,
}
#[derive(Clone, Debug, Default)]
pub struct RoomHearingHealth {
    pub state: RoomHearingState,
    pub utterances_observed: u64,
    pub wakes_emitted: u64,
    pub notes_flushed: u64,
    pub reconnects: u64,
    pub last_error: Option<String>,
}
pub struct RoomHearingSession {
    #[cfg(feature = "discord-hearing")]
    pub(crate) ears: crate::hear::worker::SharedEars,
    pub storage: Storage,
    pub options: RoomHearingOptions,
    /// The capture sessions an organ delivers, for [`RoomMicSource::Organ`].
    pub organ: Option<OrganMicFeed>,
}

/// Where the room's microphone frames come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoomMicSource {
    /// Pull Soma's HTTP capture at this origin (and poll its
    /// `/audio/direction` during speech).
    Soma(String),
    /// Take the capture sessions the body pushes into the owner's organ
    /// over `organ-live/1` (a [`OrganMicFeed`] on the session), from the
    /// sender with this endpoint id.
    Organ { sender: String },
}

/// One capture subscription the body pushed: its records in order. The
/// session ends when `records` disconnects.
pub struct MicSession {
    pub sender: String,
    /// The order the owner accepted this session's stream in, across
    /// reconnects: a later session replaces an earlier one, whichever reaches
    /// room hearing first.
    pub order: u64,
    pub records: std::sync::mpsc::Receiver<MicRecord>,
}

/// One record of a capture session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MicRecord {
    /// The complete Soma capture record (16-byte header and PCM), exactly as
    /// the HTTP capture serves it.
    Capture(Vec<u8>),
    /// The body's own speaker started or stopped, on the capture clock
    /// ([`soma_client::speaker`]).
    Speaker(soma_client::speaker::SpeakerChange),
}

/// How long after the body's speaker stops its voice may still be in the
/// room: the output path's latency and the room's echo. 0.3 s at 24 kHz.
pub const ECHO_TAIL_SAMPLES: u64 = 7_200;

/// The body's own voice on the capture clock, from its speaker changes: which
/// capture frames may hold it, decided by the frames' own coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EchoGate {
    /// The speaker has been active since this sample.
    speaking: Option<u64>,
    /// Frames starting before this sample may still hold the echo.
    quiet_from: u64,
}

impl EchoGate {
    /// Apply a change. True when it is the body having just spoken: a stop
    /// that played and is not merely the state a stream opened on.
    pub fn observe(&mut self, change: soma_client::speaker::SpeakerChange) -> bool {
        if change.active {
            self.speaking = Some(change.at_sample);
            return false;
        }
        self.speaking = None;
        // Only a voice that sounded leaves an echo; after an opening state
        // only what remains of it counts (nothing, long after the stop).
        if change.played {
            self.quiet_from = self
                .quiet_from
                .max(change.at_sample.saturating_add(ECHO_TAIL_SAMPLES));
        }
        change.played && !change.initial
    }

    /// Whether the capture frame `[start, end)` may hold the body's voice.
    pub fn holds(&self, start: u64, end: u64) -> bool {
        self.speaking.is_some_and(|since| end > since) || start < self.quiet_from
    }
}

/// Capture sessions as they begin, one after another.
pub type OrganMicFeed = std::sync::mpsc::Receiver<MicSession>;

impl RoomHearingSession {
    /// Attach the organ's capture sessions ([`RoomMicSource::Organ`]).
    pub fn with_organ_feed(mut self, feed: OrganMicFeed) -> Self {
        self.organ = Some(feed);
        self
    }
}

pub fn validate_soma_url(value: &str) -> Result<()> {
    let url = reqwest::Url::parse(value).context("parse Soma origin")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "Soma URL must be an HTTP(S) origin without credentials, path, query or fragment"
    );
    Ok(())
}
impl RoomHearingOptions {
    pub fn validate(&self) -> Result<()> {
        match &self.mic {
            RoomMicSource::Soma(url) => validate_soma_url(url)?,
            RoomMicSource::Organ { sender } => ensure!(
                !sender.trim().is_empty(),
                "an organ microphone needs its sender's endpoint id"
            ),
        }
        ensure!(
            !self.from.trim().is_empty() && !self.to.trim().is_empty(),
            "room sender and recipient are required"
        );
        self.addressing.validate()?;
        ensure!(
            self.min_guest_enroll_dur_s.is_finite() && self.min_guest_enroll_dur_s >= 0.0,
            "minimum guest duration must be finite and nonnegative"
        );
        ensure!(
            self.reconnect_backoff_ms > 0 && self.reconnect_backoff_ms <= 30_000,
            "backoff must be 1..=30000 ms"
        );
        for source in [&self.silero_vad, &self.campplus]
            .into_iter()
            .chain(self.overlap.iter())
        {
            if let RoomHearingModelSource::PilePath(path) = source {
                ensure!(path.is_absolute(), "model pile path must be absolute");
            }
        }
        Ok(())
    }
}
/// Portable preparation for an injected listener; performs no network or model I/O.
pub fn prepare_validated(
    storage: Storage,
    options: RoomHearingOptions,
) -> Result<RoomHearingSession> {
    options.validate()?;
    let needs_models = options.transcribe
        || [&options.silero_vad, &options.campplus]
            .into_iter()
            .chain(options.overlap.iter())
            .any(|s| matches!(s, RoomHearingModelSource::CollectionRoot(_)));
    ensure!(
        !needs_models || storage.models_collection().is_some(),
        "room hearing workspace has no models role"
    );
    Ok(RoomHearingSession {
        storage,
        options,
        organ: None,
        #[cfg(feature = "discord-hearing")]
        ears: Default::default(),
    })
}
pub fn prepare(storage: Storage, options: RoomHearingOptions) -> Result<RoomHearingSession> {
    let session = prepare_validated(storage, options)?;
    #[cfg(not(feature = "discord-hearing"))]
    {
        let _ = session;
        bail!(NO_ROOM_HEARING)
    }
    #[cfg(feature = "discord-hearing")]
    {
        Ok(session)
    }
}

/// The HTTP read is cancellable even when the server sends headers and then stalls.
/// Only transport failures reconnect; model and publication failures terminate.
pub fn run_until_with_listener<B: RoomHearBackend>(
    session: RoomHearingSession,
    mut listener: RoomListener<B>,
    stop: &AtomicBool,
    mut on_health: impl FnMut(&RoomHearingHealth),
) -> Result<()> {
    crate::tls::install_default_provider();
    let mut health = RoomHearingHealth {
        state: RoomHearingState::Starting,
        ..Default::default()
    };
    on_health(&health);
    let mut collector = RoomTableCollector::new(session.options.addressing.clone())?;
    let mut sink =
        MessageRoomTableSink::new(session.storage, &session.options.from, &session.options.to)?
            .with_header(&session.options.header)
            .with_flush_notes_on_end(session.options.flush_notes_on_end);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(2))
        .no_proxy()
        .build()?;
    let mut delay = session.options.reconnect_backoff_ms;
    // Organ sessions: a newer one waiting to be heard, and the lowest order
    // still accepted.
    let mut newer: Option<MicSession> = None;
    let mut floor = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let mut delay_reset = false;
        let result: Result<()> = match &session.options.mic {
            RoomMicSource::Soma(soma_url) => (|| {
                let request = client
                    .get(format!(
                        "{}{}",
                        soma_url.trim_end_matches('/'),
                        soma_client::capture_path()
                    ))
                    .send();
                let mut response = rt
                    .block_on(cancellable(request, stop))?
                    .context("open Soma capture")?
                    .error_for_status()?;
                ensure!(
                    response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        == Some(soma_client::CONTENT_TYPE),
                    "invalid Soma content type"
                );
                ensure!(
                    response
                        .headers()
                        .get(soma_client::FRAME_SAMPLES_HEADER)
                        .and_then(|v| v.to_str().ok())
                        == Some(soma_client::FRAME_SAMPLES.to_string().as_str()),
                    "invalid Soma frame size"
                );
                let start = response
                    .headers()
                    .get(soma_client::FRAME_START_HEADER)
                    .context("missing Soma stream start")?
                    .to_str()?;
                let (mut frame, mut sample) = soma_client::parse_start(start)?;
                listener.segmenter.reset_stream().map_err(Fatal)?;
                listener.bearing.reset();
                listener.active_frames_in_burst = 0;
                listener.stream_origin_ms = Some(super::now_ms()?);
                health.state = RoomHearingState::Listening;
                health.last_error = None;
                on_health(&health);
                let mut pending = Vec::new();
                loop {
                    let chunk = rt
                        .block_on(cancellable(response.chunk(), stop))??
                        .context("Soma stream ended")?;
                    pending.extend_from_slice(&chunk);
                    let mut consumed = 0;
                    while pending.len() - consumed >= soma_client::RECORD_BYTES {
                        if stop.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        let end = consumed + soma_client::RECORD_BYTES;
                        let mut decoder = soma_client::FrameDecoder::starting_at(
                            &pending[consumed..end],
                            frame,
                            sample,
                        );
                        let decoded = decoder.next_frame()?;
                        frame += 1;
                        sample += soma_client::FRAME_SAMPLES as u64;
                        consumed = end;
                        // Model/publication errors are not recoverable transport failures.
                        let direction = if listener.cfg.poll_direction
                            && frame % listener.cfg.direction_poll_frames.max(1) as u64 == 0
                        {
                            let request = async {
                                client
                                    .get(format!(
                                        "{}{}",
                                        soma_url.trim_end_matches('/'),
                                        soma_client::audio_direction::PATH
                                    ))
                                    .send()
                                    .await?
                                    .error_for_status()?
                                    .json::<Option<soma_client::audio_direction::Reading>>()
                                    .await
                            };
                            rt.block_on(async {
                                tokio::time::timeout(Duration::from_millis(250), request).await
                            })
                            .ok()
                            .and_then(|r| r.ok())
                            .flatten()
                        } else {
                            None
                        };
                        delay_reset |= 0 < hear(
                            &mut listener,
                            &mut collector,
                            &mut sink,
                            &mut health,
                            &mut on_health,
                            &decoded.samples,
                            direction,
                        )?;
                    }
                    pending.drain(..consumed);
                }
            })(),
            RoomMicSource::Organ { .. } => (|| {
                let feed = session
                    .organ
                    .as_ref()
                    .context("an organ microphone needs its capture feed")
                    .map_err(Fatal)?;
                let mic = loop {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    if let Some(mic) = newer.take() {
                        break mic;
                    }
                    match feed.recv_timeout(Duration::from_millis(25)) {
                        Ok(mic) if mic.order >= floor => break mic,
                        Ok(_) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            return Err(Fatal(anyhow::anyhow!("the organ feed closed")).into());
                        }
                    }
                };
                listener.segmenter.reset_stream().map_err(Fatal)?;
                listener.bearing.reset();
                listener.active_frames_in_burst = 0;
                listener.stream_origin_ms = Some(super::now_ms()?);
                health.state = RoomHearingState::Listening;
                health.last_error = None;
                on_health(&health);
                floor = mic.order + 1;
                // The first record says where the body's clock is; every
                // later one must follow it exactly, as on the HTTP stream.
                let mut next: Option<(u64, u64)> = None;
                // The body's own voice, on the capture clock: held frames are
                // heard as silence, so the segmenter's clock runs on and words
                // said before the voice began still close as their own
                // utterance.
                let mut gate = EchoGate::default();
                loop {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    // The newest accepted session wins, even if it reached
                    // room hearing first; an older one that arrives late is
                    // dropped, which ends its stream.
                    while let Ok(candidate) = feed.try_recv() {
                        if candidate.order >= floor {
                            floor = candidate.order + 1;
                            newer = Some(candidate);
                        }
                    }
                    if let Some(candidate) = &newer {
                        bail!(
                            "capture session {} from {} replaces session {}",
                            candidate.order,
                            candidate.sender,
                            mic.order
                        );
                    }
                    let record = match mic.records.recv_timeout(Duration::from_millis(25)) {
                        Ok(MicRecord::Speaker(change)) => {
                            if gate.observe(change) {
                                collector.note_self_spoke(super::now_ms()?);
                            }
                            continue;
                        }
                        Ok(MicRecord::Capture(record)) => record,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            bail!("the capture session from {} ended", mic.sender)
                        }
                    };
                    ensure!(
                        record.len() == soma_client::RECORD_BYTES,
                        "an organ capture record of {} bytes, not {}",
                        record.len(),
                        soma_client::RECORD_BYTES
                    );
                    let (frame, sample) = match next {
                        Some(next) => next,
                        None => (
                            u64::from_le_bytes(record[..8].try_into()?),
                            u64::from_le_bytes(record[8..16].try_into()?),
                        ),
                    };
                    let decoded =
                        soma_client::FrameDecoder::starting_at(&record[..], frame, sample)
                            .next_frame()?;
                    let end = sample + soma_client::FRAME_SAMPLES as u64;
                    next = Some((frame + 1, end));
                    let held = gate.holds(sample, end);
                    let silence;
                    let samples: &[f32] = if held {
                        silence = vec![0.0f32; decoded.samples.len()];
                        &silence
                    } else {
                        &decoded.samples
                    };
                    delay_reset |= 0 < hear(
                        &mut listener,
                        &mut collector,
                        &mut sink,
                        &mut health,
                        &mut on_health,
                        samples,
                        None,
                    )?;
                }
            })(),
        };
        if delay_reset {
            delay = session.options.reconnect_backoff_ms;
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Err(error) = result {
            if error.downcast_ref::<Fatal>().is_some() {
                health.state = RoomHearingState::Failed;
                health.last_error = Some(format!("{error:#}"));
                on_health(&health);
                return Err(error);
            }
            health.last_error = Some(format!("{error:#}"));
        }
        // Flush and discard unfinished speech, including its accumulated direction.
        listener.segmenter.reset_stream()?;
        listener.bearing.reset();
        listener.active_frames_in_burst = 0;
        collector.yield_floor();
        health.reconnects += 1;
        health.state = RoomHearingState::Reconnecting;
        on_health(&health);
        let until = std::time::Instant::now() + Duration::from_millis(delay);
        while !stop.load(Ordering::Relaxed) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(25));
        }
        delay = delay.saturating_mul(2).min(30_000);
    }
    if session.options.flush_notes_on_end && collector.buffered_len() > 0 {
        sink.on_notes_flush(collector.drain_notes())?;
        health.notes_flushed += 1;
    }
    health.state = RoomHearingState::Stopped;
    on_health(&health);
    Ok(())
}
/// One microphone frame through the room pipeline, and whatever utterances it
/// completes through the table collector to the sink; returns how many it
/// completed. Model and publication failures are fatal, never a transport
/// retry.
fn hear<B: RoomHearBackend>(
    listener: &mut RoomListener<B>,
    collector: &mut RoomTableCollector,
    sink: &mut MessageRoomTableSink,
    health: &mut RoomHearingHealth,
    on_health: &mut impl FnMut(&RoomHearingHealth),
    samples: &[f32],
    direction: Option<soma_client::audio_direction::Reading>,
) -> Result<usize> {
    let utterances = listener.push_frame(samples, direction).map_err(Fatal)?;
    let completed = utterances.len();
    for utterance in utterances {
        health.utterances_observed += 1;
        if let RoomTableAction::Wake(batch) = collector.observe(utterance) {
            sink.on_wake(batch).map_err(Fatal)?;
            health.wakes_emitted += 1;
        }
        on_health(health);
    }
    Ok(completed)
}
#[derive(Debug)]
struct Fatal(anyhow::Error);
impl std::fmt::Display for Fatal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for Fatal {}
async fn cancellable<F: std::future::Future>(future: F, stop: &AtomicBool) -> Result<F::Output> {
    tokio::pin!(future);
    loop {
        tokio::select! {
            result = &mut future => return Ok(result),
            _ = tokio::time::sleep(Duration::from_millis(25)) => { if stop.load(Ordering::Relaxed) { bail!("room hearing stopped"); } }
        }
    }
}
#[cfg(not(feature = "discord-hearing"))]
pub fn run_until(
    _session: RoomHearingSession,
    _stop: &AtomicBool,
    _on_health: impl FnMut(&RoomHearingHealth),
) -> Result<()> {
    bail!(NO_ROOM_HEARING)
}
#[cfg(feature = "discord-hearing")]
pub fn run_until(
    session: RoomHearingSession,
    stop: &AtomicBool,
    mut on_health: impl FnMut(&RoomHearingHealth),
) -> Result<()> {
    use mary::{
        models::{
            campplus::CampPlus, silero_vad::SileroVad, voxtral::overlap::VoxtralOverlapDetector,
        },
        nn::backend::hear::{Device, Raw},
    };
    if stop.load(Ordering::Relaxed) {
        on_health(&RoomHearingHealth {
            state: RoomHearingState::Stopped,
            ..Default::default()
        });
        return Ok(());
    }
    on_health(&RoomHearingHealth {
        state: RoomHearingState::Starting,
        ..Default::default()
    });
    let options = &session.options;
    let needs_models = options.transcribe
        || [&options.silero_vad, &options.campplus]
            .into_iter()
            .chain(options.overlap.iter())
            .any(|s| matches!(s, RoomHearingModelSource::CollectionRoot(_)));
    let models = if needs_models {
        Some(crate::model_storage::models_from_storage(&session.storage)?)
    } else {
        None
    };
    let device = Device::default();
    macro_rules! load {
        ($ty:ident, $source:expr) => {
            match $source {
                RoomHearingModelSource::PilePath(path) => $ty::<Raw>::from_pile(&device, path)?,
                RoomHearingModelSource::CollectionRoot(root) => {
                    let m = models.as_ref().context("missing models snapshot")?;
                    $ty::<Raw>::from_graph(&device, m.facts(), m.store(), *root)?
                }
            }
        };
    }
    let vad = load!(SileroVad, &options.silero_vad);
    let encoder = load!(CampPlus, &options.campplus);
    let overlap = match &options.overlap {
        Some(source) => Some(load!(VoxtralOverlapDetector, source)),
        None => None,
    };
    let ears = if options.transcribe {
        Some(
            session
                .ears
                .load(models.context("missing models snapshot")?)?,
        )
    } else {
        None
    };
    let engine = CampPlusRoomDiarizerEngine::new(session.storage.clone());
    let mut backend = CampPlusRoomBackend::new(ears, encoder, engine)
        .with_min_guest_enroll_dur_s(options.min_guest_enroll_dur_s)?;
    if let Some(detector) = overlap {
        backend = backend.with_overlap_detector(detector);
    }
    let listener = RoomListener::with_segmenter(
        RoomHearConfig::default(),
        SileroRoomSegmenter::far_field(vad)?,
        backend,
    )?;
    run_until_with_listener(session, listener, stop, on_health)
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Silent;
    impl RoomHearBackend for Silent {
        fn process_utterance(
            &mut self,
            _: &[f32],
            _: Option<AudioBearing>,
        ) -> Result<RoomUtteranceAnalysis> {
            bail!("no audio expected")
        }
    }
    fn options(url: String) -> RoomHearingOptions {
        RoomHearingOptions {
            mic: RoomMicSource::Soma(url),
            from: "listener".into(),
            to: "table".into(),
            header: String::new(),
            flush_notes_on_end: false,
            addressing: Default::default(),
            transcribe: false,
            silero_vad: RoomHearingModelSource::PilePath("/vad.pile".into()),
            campplus: RoomHearingModelSource::PilePath("/camp.pile".into()),
            overlap: None,
            min_guest_enroll_dur_s: 0.0,
            reconnect_backoff_ms: 10,
        }
    }
    /// Astra's opening cases, at the gate itself: a cold stream's "never
    /// played" opening silences nothing; an opening long after a played stop
    /// neither silences nor counts as having just spoken; a live played stop
    /// holds exactly its tail and opens the floor; an open span holds every
    /// frame reaching past its start.
    #[test]
    fn the_echo_gate_holds_by_capture_coordinates_and_openings_are_not_speech() {
        use soma_client::speaker::SpeakerChange;
        let f = soma_client::FRAME_SAMPLES as u64;
        let change = |active, at_sample, played, initial| SpeakerChange {
            active,
            at_sample,
            played,
            initial,
        };

        let mut cold = EchoGate::default();
        assert!(!cold.observe(change(false, 0, false, true)));
        assert!(!cold.holds(0, f), "a cold start is not an echo");

        let mut late = EchoGate::default();
        assert!(!late.observe(change(false, 100 * f, true, true)));
        assert!(
            !late.holds(850 * f, 851 * f),
            "a stop long ago leaves nothing"
        );
        assert!(
            late.holds(100 * f, 101 * f),
            "what remains of a tail is held"
        );

        let mut live = EchoGate::default();
        assert!(!live.observe(change(true, 38 * f, false, false)));
        assert!(
            !live.holds(37 * f, 38 * f),
            "the frame before the start is heard"
        );
        assert!(live.holds(38 * f, 39 * f));
        assert!(
            live.holds(500 * f, 501 * f),
            "an open span holds what follows"
        );
        assert!(
            live.observe(change(false, 51 * f, true, false)),
            "a played stop opens the floor"
        );
        assert!(
            live.holds(45 * f, 46 * f),
            "a late frame inside the span is held"
        );
        let tail_end = 51 * f + ECHO_TAIL_SAMPLES;
        assert!(live.holds(tail_end - 1, tail_end - 1 + f));
        assert!(
            !live.holds(tail_end, tail_end + f),
            "the tail ends where it says"
        );

        let mut cut = EchoGate::default();
        cut.observe(change(true, 10 * f, false, false));
        assert!(
            !cut.observe(change(false, 11 * f, false, false)),
            "a cut prebuffer said nothing"
        );
        assert!(!cut.holds(11 * f, 12 * f));
    }

    #[test]
    fn offline_soma_reconnects_and_cancels() -> Result<()> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", port.local_addr()?);
        drop(port);
        let dir = tempfile::tempdir()?;
        let storage = Storage::new(dir.path().join("unused.pile"), None);
        let session = prepare_validated(storage, options(url))?;
        let stop = AtomicBool::new(false);
        let mut states = Vec::new();
        run_until_with_listener(
            session,
            RoomListener::new(Default::default(), Silent)?,
            &stop,
            |h| {
                states.push(h.state);
                if h.state == RoomHearingState::Reconnecting {
                    stop.store(true, Ordering::Relaxed);
                }
            },
        )?;
        assert!(states.contains(&RoomHearingState::Reconnecting));
        assert_eq!(states.last(), Some(&RoomHearingState::Stopped));
        Ok(())
    }
    #[test]
    fn cancelled_pending_read_returns_promptly() {
        let stop = AtomicBool::new(true);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let start = std::time::Instant::now();
        assert!(rt
            .block_on(cancellable(std::future::pending::<()>(), &stop))
            .is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
    }
    #[test]
    #[cfg(not(feature = "discord-hearing"))]
    fn portable_prepare_refuses_hearing() {
        let storage = Storage::new(PathBuf::from("/unused.pile"), None);
        let error = prepare(storage, options("http://localhost:9000".into()))
            .err()
            .unwrap();
        assert_eq!(error.to_string(), NO_ROOM_HEARING);
    }
}
