//! Single-stream far-field room hearing over Soma capture and direction-of-arrival.
//!
//! Bridges the robot's single room microphone (`soma_client::SomaCapture` at
//! 24 kHz mono) and optional microphone-array direction reading
//! (`soma_client::audio_direction`) into far-field utterance segmentation
//! (`VadConfig::room_far_field`), soft-limited loudness normalization
//! (`normalize_room_segment_rms`), anti-aliased 24 kHz -> 16 kHz resampling,
//! and (under `discord-hearing`) single-pass Voxtral transcription with live
//! enrolled-speaker attribution (`LoadedSpeakerBank`), zero-enrollment guest
//! diarization (`OnlineRoomDiarizer`), back-to-back sub-turn splitting, and
//! live guest-to-voiceprint promotion. Alternatively, CampPlusRoomBackend
//! assigns one speaker per utterance with a dedicated CAM++ model and
//! optionally borrows the same Voxtral ears for transcription.

#[path = "room_live.rs"]
pub mod live;

use super::operations::{now_ms, CAPTURE_RATE, HEAR_RATE};
use super::segmenter::{
    normalize_room_segment_rms, Segment, Segmenter, VadConfig, ROOM_MAX_GAIN_DB, ROOM_TARGET_RMS,
};
use anyhow::{ensure, Context, Result};
use std::collections::VecDeque;
use std::f32::consts::{FRAC_PI_2, PI};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use triblespace::prelude::Id;

/// Exact 3:2 rational polyphase Kaiser-windowed sinc anti-aliasing resampler
/// from Soma's 24 kHz capture clock to Voxtral's 16 kHz hearing clock.
///
/// Output length is `(samples_24k.len() * 2) / 3`, so one 80 ms Soma capture
/// frame (`1,920` samples at 24 kHz) maps to exactly one 80 ms Voxtral encoder
/// frame (`1,280` samples at 16 kHz).
pub fn resample_24k_to_16k(samples_24k: &[f32]) -> Vec<f32> {
    if samples_24k.len() < 2 {
        return Vec::new();
    }
    const HALF: isize = 16;
    const BETA: f64 = 6.5;
    // Cutoff at 0.30 * 24 kHz = 7.2 kHz (< 8 kHz Nyquist of 16 kHz).
    const FC: f64 = 0.30;

    let even_taps = kaiser_sinc_phase(0.0, HALF, FC, BETA);
    let odd_taps = kaiser_sinc_phase(0.5, HALF, FC, BETA);

    let n_in = samples_24k.len();
    let n_out = ((n_in as u64 * 2) / 3) as usize;
    let max_idx = (n_in - 1) as isize;
    let mut out = Vec::with_capacity(n_out);

    for m in 0..n_out {
        let pair = (m / 2) as isize;
        let is_odd = (m & 1) == 1;
        let center = if is_odd { 3 * pair + 1 } else { 3 * pair };
        let taps = if is_odd { &odd_taps } else { &even_taps };
        let mut acc = 0.0f64;
        for (k, &w) in taps.iter().enumerate() {
            let offset = k as isize - HALF;
            let idx = (center + offset).clamp(0, max_idx) as usize;
            acc += f64::from(samples_24k[idx]) * w;
        }
        out.push(acc as f32);
    }
    out
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0f64;
    let mut term = 1.0f64;
    let half_x = 0.5 * x;
    let sq = half_x * half_x;
    for k in 1..=25 {
        term *= sq / ((k * k) as f64);
        sum += term;
        if term < 1e-15 * sum {
            break;
        }
    }
    sum
}

fn kaiser_sinc_phase(frac: f64, half: isize, fc: f64, beta: f64) -> Vec<f64> {
    let denom = bessel_i0(beta);
    let half_f = half as f64;
    let len = (2 * half + 1) as usize;
    let mut taps = Vec::with_capacity(len);
    let mut sum = 0.0f64;
    for k in 0..len {
        let j = k as isize - half;
        let d = (j as f64) - frac;
        let r = d / half_f;
        let win = if r.abs() >= 1.0 {
            0.0
        } else {
            bessel_i0(beta * (1.0 - r * r).sqrt()) / denom
        };
        let sinc = if d.abs() < 1e-12 {
            1.0
        } else {
            let arg = std::f64::consts::PI * 2.0 * fc * d;
            arg.sin() / arg
        };
        let w = 2.0 * fc * sinc * win;
        taps.push(w);
        sum += w;
    }
    if sum.abs() > 1e-12 {
        for w in &mut taps {
            *w /= sum;
        }
    }
    taps
}

/// Aggregated acoustic direction-of-arrival estimate for one utterance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioBearing {
    /// Array-relative angle in `[0, PI]` (`0` = robot left, `PI/2` = front/back,
    /// `PI` = robot right), matching `soma_client::audio_direction::Reading`.
    pub angle_radians: f32,
    /// Right-handed head-relative yaw in `[-PI/2, +PI/2]` (`+` = robot left,
    /// `-` = robot right, `0` = straight ahead/behind).
    pub yaw_radians: f32,
    /// True for a linear microphone array (Reachy Mini XVF3800) which cannot
    /// disambiguate front from back along the arc without visual or head-turn cues.
    pub front_back_ambiguous: bool,
    /// Number of active-speech direction samples combined into this estimate.
    pub samples: usize,
    /// Latest Soma wall-clock Unix timestamp (seconds) among combined samples.
    pub read_unix_s: f64,
}

impl AudioBearing {
    /// Human-readable directional cue in degrees relative to straight ahead.
    pub fn format_short(&self) -> String {
        let deg = self.yaw_radians.to_degrees();
        if deg.abs() < 5.0 {
            "~0° center".to_owned()
        } else if deg > 0.0 {
            format!("~+{:.0}° left", deg)
        } else {
            format!("~{:.0}° right", deg)
        }
    }
}

/// Accumulates active-speech direction readings during one VAD segment.
///
/// Strictly ignores readings with `speech_detected == false` (which the XVF3800
/// firmware reports as a stale held angle) and non-finite values.
#[derive(Clone, Debug, Default)]
pub struct BearingAccumulator {
    sum_cos: f64,
    sum_sin: f64,
    samples: usize,
    last_unix_s: f64,
}

impl BearingAccumulator {
    pub fn observe(&mut self, reading: soma_client::audio_direction::Reading) {
        if !reading.speech_detected || !reading.angle_radians.is_finite() {
            return;
        }
        let clamped = f64::from(reading.angle_radians.clamp(0.0, PI));
        self.sum_cos += clamped.cos();
        self.sum_sin += clamped.sin();
        self.samples += 1;
        if reading.read_unix_s.is_finite() {
            self.last_unix_s = reading.read_unix_s;
        }
    }

    pub fn take_finished(&mut self) -> Option<AudioBearing> {
        let out = self.finish();
        self.reset();
        out
    }

    pub fn finish(&self) -> Option<AudioBearing> {
        if self.samples == 0 {
            return None;
        }
        let norm = (self.sum_cos * self.sum_cos + self.sum_sin * self.sum_sin).sqrt();
        if norm < 1e-9 {
            return None;
        }
        let angle = (self.sum_sin.atan2(self.sum_cos) as f32).clamp(0.0, PI);
        Some(AudioBearing {
            angle_radians: angle,
            yaw_radians: FRAC_PI_2 - angle,
            front_back_ambiguous: true,
            samples: self.samples,
            read_unix_s: self.last_unix_s,
        })
    }

    pub fn reset(&mut self) {
        self.sum_cos = 0.0;
        self.sum_sin = 0.0;
        self.samples = 0;
        self.last_unix_s = 0.0;
    }
}

/// Speaker identity attributed to a room utterance or sub-turn.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomSpeakerLabel {
    Known {
        person: Id,
        label: String,
        score: f64,
        margin: Option<f64>,
    },
    Guest {
        guest_id: u32,
        score: f32,
        is_new_guest: bool,
    },
    Overlap {
        score: f32,
    },
    Unattributed {
        reason: String,
    },
}

impl RoomSpeakerLabel {
    pub fn display_name(&self) -> String {
        match self {
            Self::Known { label, .. } => label.clone(),
            Self::Guest { guest_id, .. } => format!("Guest {guest_id}"),
            Self::Overlap { .. } => "Overlap".to_owned(),
            Self::Unattributed { .. } => "Unknown".to_owned(),
        }
    }

    pub fn is_overlap(&self) -> bool {
        matches!(self, Self::Overlap { .. })
    }

    pub fn same_speaker_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Known { person: a, .. }, Self::Known { person: b, .. }) => a == b,
            (Self::Guest { guest_id: a, .. }, Self::Guest { guest_id: b, .. }) => a == b,
            (Self::Unattributed { .. }, Self::Unattributed { .. }) => true,
            _ => false,
        }
    }
}

/// One speaker-attributed sub-turn inside a longer room VAD segment (for example
/// when two people speak back-to-back without an 800 ms pause between them).
#[derive(Clone, Debug, PartialEq)]
pub struct RoomSubTurn {
    pub start_s: f64,
    pub end_s: f64,
    pub speaker: RoomSpeakerLabel,
    pub frames: usize,
}

/// Output of one room backend analysis pass on a normalized 16 kHz utterance.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomUtteranceAnalysis {
    pub text: String,
    pub speaker: RoomSpeakerLabel,
    pub sub_turns: Vec<RoomSubTurn>,
}

/// One completed, normalized, speaker-attributed room utterance.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomUtterance {
    pub utc_ms: u64,
    pub start_s: f64,
    pub end_s: f64,
    pub dur_s: f64,
    pub forced_split: bool,
    pub text: String,
    pub speaker: RoomSpeakerLabel,
    pub sub_turns: Vec<RoomSubTurn>,
    pub bearing: Option<AudioBearing>,
    pub input_rms: f32,
    pub normalized_rms: f32,
    pub pcm_16k: Vec<f32>,
}

impl RoomUtterance {
    /// Compact human- and resident-readable transcript line with speaker,
    /// multi-speaker sub-turn switch cue (if any), acoustic bearing, and
    /// explicit `[cont]` suffix when a hard max-duration cap forced the split.
    pub fn format_line(&self) -> String {
        let who = if self.sub_turns.len() > 1 {
            self.sub_turns
                .iter()
                .map(|t| t.speaker.display_name())
                .collect::<Vec<_>>()
                .join(" -> ")
        } else {
            self.speaker.display_name()
        };
        let suffix = if self.forced_split { " [cont]" } else { "" };
        match self.bearing {
            Some(b) => format!(
                "[{who} | {}] {}{suffix}",
                b.format_short(),
                self.text.trim()
            ),
            None => format!("[{who}] {}{suffix}", self.text.trim()),
        }
    }
}

/// Configuration for [`RoomListener`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RoomHearConfig {
    /// Use the far-field room VAD profile (`-55 dBFS` floor, `+8.9 dB` ratio)
    /// rather than close-mic default (`-42 dBFS`). Default: `true`.
    pub far_field_vad: bool,
    /// Optional silence duration override (ms) to close an utterance.
    pub end_silence_ms: Option<usize>,
    /// Target RMS for soft-limited per-segment loudness normalization.
    pub normalize_target_rms: f32,
    /// Maximum linear gain (dB) applied to quiet far-field speech.
    pub normalize_max_gain_db: f32,
    /// Drop segments shorter than this duration (seconds) before inference.
    pub min_dur_s: f64,
    /// Poll Soma's `/audio/direction` at most once every N 80 ms active frames.
    pub direction_poll_frames: usize,
    /// Whether to poll `/audio/direction` when running [`RoomListener::run_soma_stream`].
    pub poll_direction: bool,
}

impl Default for RoomHearConfig {
    fn default() -> Self {
        Self {
            far_field_vad: true,
            end_silence_ms: None,
            normalize_target_rms: ROOM_TARGET_RMS,
            normalize_max_gain_db: ROOM_MAX_GAIN_DB,
            min_dur_s: 0.25,
            direction_poll_frames: 3,
            poll_direction: true,
        }
    }
}

impl RoomHearConfig {
    fn vad_config(&self) -> VadConfig {
        let base = if self.far_field_vad {
            VadConfig::room_far_field()
        } else {
            VadConfig::default()
        };
        match self.end_silence_ms {
            Some(ms) => base.with_end_silence_ms(ms),
            None => base,
        }
    }
}

/// Injectable room speech + attribution backend so the Soma capture, far-field
/// VAD, RMS normalization, 24k->16k resampling, and DoA pipeline can be tested
/// deterministically without a GPU and driven by Voxtral NVFP4 on a Spark.
pub trait RoomHearBackend {
    fn process_utterance(
        &mut self,
        pcm_16k: &[f32],
        bearing: Option<AudioBearing>,
    ) -> Result<RoomUtteranceAnalysis>;
}

/// Completed speech segment emitted by a [`RoomSegmenter`], carrying explicit
/// `forced_split` provenance when a hard max-duration ceiling closed the segment.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomVadSegment {
    pub samples: Vec<f32>,
    pub rate: usize,
    pub start_s: f64,
    pub end_s: f64,
    pub forced_split: bool,
}

impl RoomVadSegment {
    pub fn dur_s(&self) -> f64 {
        self.end_s - self.start_s
    }
}

/// Pluggable streaming speech segmenter for [`RoomListener`].
///
/// Defaults to [`EnergyRoomSegmenter`] (`VadConfig::room_far_field`), and under
/// `discord-hearing` accepts native Burn [`SileroRoomSegmenter`] for far-field
/// rooms where broadband RMS energy cannot separate speech from stationary noise.
pub trait RoomSegmenter {
    fn reset_stream(&mut self) -> Result<()> {
        self.flush(&mut |_| {})
    }
    fn in_speech(&self) -> bool;
    fn push_24k(
        &mut self,
        samples_24k: &[f32],
        on_segment: &mut dyn FnMut(RoomVadSegment),
    ) -> Result<()>;
    fn flush(&mut self, on_segment: &mut dyn FnMut(RoomVadSegment)) -> Result<()>;
}

/// Default broadband RMS energy room segmenter wrapping [`Segmenter`].
pub struct EnergyRoomSegmenter {
    cfg: RoomHearConfig,
    inner: Segmenter,
}

impl EnergyRoomSegmenter {
    pub fn new(cfg: RoomHearConfig) -> Self {
        Self {
            cfg,
            inner: Segmenter::new(CAPTURE_RATE, cfg.vad_config()),
        }
    }

    fn map_seg(seg: Segment) -> RoomVadSegment {
        RoomVadSegment {
            samples: seg.samples,
            rate: seg.rate,
            start_s: seg.start_s,
            end_s: seg.end_s,
            forced_split: seg.forced_split,
        }
    }
}

impl RoomSegmenter for EnergyRoomSegmenter {
    fn reset_stream(&mut self) -> Result<()> {
        self.inner = Segmenter::new(CAPTURE_RATE, self.cfg.vad_config());
        Ok(())
    }
    fn in_speech(&self) -> bool {
        self.inner.captured().is_some()
    }

    fn push_24k(
        &mut self,
        samples_24k: &[f32],
        on_segment: &mut dyn FnMut(RoomVadSegment),
    ) -> Result<()> {
        self.inner
            .push(samples_24k, &mut |seg| on_segment(Self::map_seg(seg)));
        Ok(())
    }

    fn flush(&mut self, on_segment: &mut dyn FnMut(RoomVadSegment)) -> Result<()> {
        self.inner.flush(&mut |seg| on_segment(Self::map_seg(seg)));
        Ok(())
    }
}

/// Stateful single-microphone room listener over 24 kHz Soma frames.
pub struct RoomListener<B> {
    cfg: RoomHearConfig,
    segmenter: Box<dyn RoomSegmenter>,
    bearing: BearingAccumulator,
    active_frames_in_burst: usize,
    backend: B,
    stream_origin_ms: Option<u64>,
}

impl<B: RoomHearBackend> RoomListener<B> {
    pub fn new(cfg: RoomHearConfig, backend: B) -> Result<Self> {
        let segmenter = EnergyRoomSegmenter::new(cfg);
        Self::with_segmenter(cfg, segmenter, backend)
    }

    /// Construct a [`RoomListener`] with an explicit speech-content [`RoomSegmenter`]
    /// (for example [`SileroRoomSegmenter`] on far-field reverberant room mics).
    pub fn with_segmenter(
        cfg: RoomHearConfig,
        segmenter: impl RoomSegmenter + 'static,
        backend: B,
    ) -> Result<Self> {
        ensure!(
            cfg.min_dur_s.is_finite() && cfg.min_dur_s >= 0.0,
            "min_dur_s must be finite and nonnegative"
        );
        ensure!(
            cfg.normalize_target_rms.is_finite() && cfg.normalize_target_rms > 0.0,
            "normalize_target_rms must be finite and positive"
        );
        ensure!(
            cfg.normalize_max_gain_db.is_finite() && cfg.normalize_max_gain_db >= 0.0,
            "normalize_max_gain_db must be finite and nonnegative"
        );
        Ok(Self {
            cfg,
            segmenter: Box::new(segmenter),
            bearing: BearingAccumulator::default(),
            active_frames_in_burst: 0,
            backend,
            stream_origin_ms: None,
        })
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// True while the active room segmenter is currently inside an open speech segment.
    pub fn in_speech(&self) -> bool {
        self.segmenter.in_speech()
    }

    /// Feed one 24 kHz mono PCM frame (and optional concurrent direction reading)
    /// into the far-field room pipeline, returning any completed utterances.
    pub fn push_frame(
        &mut self,
        samples_24k: &[f32],
        direction: Option<soma_client::audio_direction::Reading>,
    ) -> Result<Vec<RoomUtterance>> {
        let mut completed: Vec<(RoomVadSegment, Option<AudioBearing>)> = Vec::new();
        let bearing = &mut self.bearing;
        let active_frames = &mut self.active_frames_in_burst;
        self.segmenter.push_24k(samples_24k, &mut |seg| {
            completed.push((seg, bearing.take_finished()));
            *active_frames = 0;
        })?;

        if self.segmenter.in_speech() {
            if let Some(reading) = direction {
                self.bearing.observe(reading);
            }
            self.active_frames_in_burst += 1;
        } else {
            self.bearing.reset();
            self.active_frames_in_burst = 0;
        }

        let mut out = Vec::with_capacity(completed.len());
        for (seg, seg_bearing) in completed {
            if let Some(utt) = self.finalize_segment(seg, seg_bearing)? {
                out.push(utt);
            }
        }
        Ok(out)
    }

    /// Flush any trailing open speech segment when the stream ends.
    pub fn flush(&mut self) -> Result<Vec<RoomUtterance>> {
        let mut completed: Vec<(RoomVadSegment, Option<AudioBearing>)> = Vec::new();
        let bearing = &mut self.bearing;
        let active_frames = &mut self.active_frames_in_burst;
        self.segmenter.flush(&mut |seg| {
            completed.push((seg, bearing.take_finished()));
            *active_frames = 0;
        })?;
        self.bearing.reset();
        self.active_frames_in_burst = 0;

        let mut out = Vec::with_capacity(completed.len());
        for (seg, seg_bearing) in completed {
            if let Some(utt) = self.finalize_segment(seg, seg_bearing)? {
                out.push(utt);
            }
        }
        Ok(out)
    }

    /// Stream live 24 kHz framed PCM from a Soma HTTP endpoint (`soma_base`),
    /// polling `/audio/direction` fail-soft during active speech and invoking
    /// `on_utterance` for every completed room utterance until EOF, `stop`, or
    /// `max_utterances` is reached.
    pub fn run_soma_stream(
        &mut self,
        soma_base: &str,
        max_utterances: Option<usize>,
        stop: &AtomicBool,
        mut on_utterance: impl FnMut(RoomUtterance) -> Result<()>,
    ) -> Result<usize> {
        let mut capture = soma_client::SomaCapture::open(soma_base)
            .with_context(|| format!("open Soma room capture at {soma_base}"))?;
        self.segmenter.reset_stream()?;
        self.bearing.reset();
        self.active_frames_in_burst = 0;
        self.stream_origin_ms = Some(now_ms()?);
        let dir_client = if self.cfg.poll_direction {
            Some(
                reqwest::blocking::Client::builder()
                    .connect_timeout(Duration::from_millis(250))
                    .timeout(Duration::from_millis(250))
                    .no_proxy()
                    .build()
                    .context("build Soma direction HTTP client")?,
            )
        } else {
            None
        };
        let poll_every = self.cfg.direction_poll_frames.max(1);
        let mut emitted = 0usize;

        while !stop.load(Ordering::Relaxed) {
            if max_utterances.is_some_and(|limit| emitted >= limit) {
                break;
            }
            let frame = match capture.next_frame() {
                Ok(frame) => frame,
                Err(error) => {
                    let msg = format!("{error:#}");
                    if msg.contains("ended between frames") {
                        break;
                    }
                    return Err(error).context("read Soma room capture frame");
                }
            };

            let should_poll = dir_client.is_some()
                && (self.in_speech() || frame_rms(&frame.samples) >= 0.0018)
                && (self.active_frames_in_burst == 0
                    || self.active_frames_in_burst % poll_every == 0);
            let reading = if should_poll {
                dir_client
                    .as_ref()
                    .and_then(|c| soma_client::audio_direction::read(c, soma_base).ok())
                    .flatten()
            } else {
                None
            };

            let utterances = self.push_frame(&frame.samples, reading)?;
            for utt in utterances {
                on_utterance(utt)?;
                emitted += 1;
                if max_utterances.is_some_and(|limit| emitted >= limit) {
                    return Ok(emitted);
                }
            }
        }

        if !max_utterances.is_some_and(|limit| emitted >= limit) {
            for utt in self.flush()? {
                on_utterance(utt)?;
                emitted += 1;
                if max_utterances.is_some_and(|limit| emitted >= limit) {
                    break;
                }
            }
        }
        Ok(emitted)
    }

    /// Stream live 24 kHz framed PCM from a Soma HTTP endpoint (`soma_base`)
    /// through [`RoomTableCollector`] into a [`RoomTableSink`], waking only when
    /// an addressing rule fires while keeping background chatter in rolling notes.
    pub fn run_soma_table(
        &mut self,
        soma_base: &str,
        max_utterances: Option<usize>,
        stop: &AtomicBool,
        collector: &mut RoomTableCollector,
        sink: &mut impl RoomTableSink,
    ) -> Result<RoomTableRunSummary> {
        let mut summary = RoomTableRunSummary::default();
        self.run_soma_stream(soma_base, max_utterances, stop, |utt| {
            summary.utterances_observed += 1;
            match collector.observe(utt) {
                RoomTableAction::IgnoredEmpty => {
                    summary.ignored_empty += 1;
                }
                RoomTableAction::NoteOnly => {}
                RoomTableAction::Wake(batch) => {
                    sink.on_wake(batch)?;
                    summary.wakes_emitted += 1;
                }
            }
            Ok(())
        })?;
        if collector.buffered_len() > 0 {
            let notes = collector.drain_notes();
            if !notes.utterances.is_empty() {
                sink.on_notes_flush(notes)?;
                summary.notes_flushed += 1;
            }
        }
        Ok(summary)
    }

    fn finalize_segment(
        &mut self,
        seg: RoomVadSegment,
        bearing: Option<AudioBearing>,
    ) -> Result<Option<RoomUtterance>> {
        let dur_s = seg.dur_s();
        if dur_s < self.cfg.min_dur_s || seg.samples.is_empty() {
            return Ok(None);
        }
        let input_rms = frame_rms(&seg.samples);
        let normalized = normalize_room_segment_rms(
            &seg.samples,
            self.cfg.normalize_target_rms,
            self.cfg.normalize_max_gain_db,
        );
        let normalized_rms = frame_rms(&normalized);
        let pcm_16k = if seg.rate == HEAR_RATE {
            normalized
        } else if seg.rate == CAPTURE_RATE {
            resample_24k_to_16k(&normalized)
        } else {
            anyhow::bail!("unsupported room capture sample rate {}", seg.rate);
        };
        if pcm_16k.is_empty() {
            return Ok(None);
        }

        // Fix event time before inference. The live stream supplies a local
        // subscription anchor, not a claim about the robot's wall clock.
        let utc_ms = match self.stream_origin_ms {
            Some(origin) => origin.saturating_add((seg.end_s.max(0.0) * 1000.0) as u64),
            None => now_ms()?,
        };
        let analysis = self.backend.process_utterance(&pcm_16k, bearing)?;
        Ok(Some(RoomUtterance {
            utc_ms,
            start_s: seg.start_s,
            end_s: seg.end_s,
            dur_s,
            forced_split: seg.forced_split,
            text: analysis.text,
            speaker: analysis.speaker,
            sub_turns: analysis.sub_turns,
            bearing,
            input_rms,
            normalized_rms,
            pcm_16k,
        }))
    }
}

fn frame_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mean_sq = samples
        .iter()
        .map(|&s| f64::from(s) * f64::from(s))
        .sum::<f64>()
        / samples.len() as f64;
    mean_sq.sqrt() as f32
}

// ---------------------------------------------------------------------------
// Open-world room addressing & conversation-notes collector
// ---------------------------------------------------------------------------

/// Caller-supplied addressing policy for [`RoomTableCollector`].
///
/// Nothing is hardcoded to a particular persona, speaker, or game: callers pass
/// the names/aliases and optional turn-handover cues appropriate for the room.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoomAddressingConfig {
    /// Names or aliases that directly address this listener (e.g. own name
    /// and/or active character name). Empty by default.
    pub wake_names: Vec<String>,
    /// Optional turn-handover cues (e.g. tabletop cues). Empty by default.
    pub turn_cues: Vec<String>,
    /// Seconds after `note_self_spoke` (or after the last wake) during which a
    /// reply from the active interlocutor wakes without repeating a wake name.
    /// Set to `0.0` to disable follow-up wakes.
    pub follow_up_window_s: f64,
    /// Angular tolerance (radians) for matching an anonymous `Guest` follow-up
    /// at the same chair when both utterances carry an [`AudioBearing`].
    pub follow_up_bearing_rad: f32,
    /// When true, any non-overlap speaker within `follow_up_window_s` wakes
    /// (useful for 1-on-1 rooms). Default `false` keeps group rooms quiet when
    /// bystanders talk across the table.
    pub follow_up_any_speaker: bool,
    /// Allow an explicit `wake_names` call inside an `Overlap` utterance to
    /// wake the listener. `turn_cues` and `FollowUp` stay suppressed on overlap.
    pub allow_overlap_name_wake: bool,
    /// Rolling capacity of buffered utterances kept between wakes. Excess older
    /// utterances are dropped and counted explicitly in `omitted_earlier`.
    pub max_buffered_notes: usize,
}

impl Default for RoomAddressingConfig {
    fn default() -> Self {
        Self {
            wake_names: Vec::new(),
            turn_cues: Vec::new(),
            follow_up_window_s: 12.0,
            follow_up_bearing_rad: 0.45,
            follow_up_any_speaker: false,
            allow_overlap_name_wake: true,
            max_buffered_notes: 64,
        }
    }
}

impl RoomAddressingConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.follow_up_window_s.is_finite() && self.follow_up_window_s >= 0.0,
            "follow_up_window_s must be finite and nonnegative"
        );
        ensure!(
            self.follow_up_bearing_rad.is_finite() && self.follow_up_bearing_rad >= 0.0,
            "follow_up_bearing_rad must be finite and nonnegative"
        );
        ensure!(
            self.max_buffered_notes >= 1,
            "max_buffered_notes must be at least 1"
        );
        Ok(())
    }
}

/// Reason [`RoomTableCollector::observe`] escalated accumulated room notes into
/// an active wake.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomWakeTrigger {
    DirectName { matched: String },
    TurnCue { matched: String },
    FollowUp { elapsed_s: f64 },
}

/// Accumulated room utterances delivered on a wake, with explicit omission scope.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomWakeBatch {
    pub trigger: RoomWakeTrigger,
    pub utterances: Vec<RoomUtterance>,
    pub omitted_earlier: usize,
}

impl RoomWakeBatch {
    pub fn format_transcript(&self) -> String {
        format_room_batch(&self.utterances, self.omitted_earlier)
    }
}

/// Accumulated room utterances drained for note-keeping without waking a reply.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomNotesBatch {
    pub utterances: Vec<RoomUtterance>,
    pub omitted_earlier: usize,
}

impl RoomNotesBatch {
    pub fn format_transcript(&self) -> String {
        format_room_batch(&self.utterances, self.omitted_earlier)
    }
}

/// Outcome of observing one [`RoomUtterance`] at a group table.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomTableAction {
    /// Utterance had no non-whitespace transcript text; ignored cleanly.
    IgnoredEmpty,
    /// Buffered into rolling room notes without waking a turn.
    NoteOnly,
    /// Addressed or active follow-up detected; drains rolling notes into one wake.
    Wake(RoomWakeBatch),
}

/// Counts returned by [`RoomListener::run_soma_table`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RoomTableRunSummary {
    pub utterances_observed: usize,
    pub ignored_empty: usize,
    pub wakes_emitted: usize,
    pub notes_flushed: usize,
}

/// Delivery sink for [`RoomListener::run_soma_table`].
pub trait RoomTableSink {
    fn on_wake(&mut self, batch: RoomWakeBatch) -> Result<()>;

    fn on_notes_flush(&mut self, _batch: RoomNotesBatch) -> Result<()> {
        Ok(())
    }
}

/// Colony [`crate::message::Message`] sink for [`RoomListener::run_soma_table`].
///
/// Delivers each addressed [`RoomWakeBatch`] as one literal colony message from
/// explicit active Relations persona `from` to recipient `to` (persona or group)
/// over the shared [`crate::storage::Storage`]. Zero hardcoded names or personas.
pub struct MessageRoomTableSink {
    message: crate::message::Message,
    from: String,
    to: String,
    header: Option<String>,
    flush_notes_on_end: bool,
}

impl MessageRoomTableSink {
    pub fn new(
        storage: crate::storage::Storage,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> Result<Self> {
        let from = from.into();
        let to = to.into();
        ensure!(!from.trim().is_empty(), "room table sink sender is empty");
        ensure!(!to.trim().is_empty(), "room table sink recipient is empty");
        Ok(Self {
            message: crate::message::Message::with_storage(storage),
            from,
            to,
            header: None,
            flush_notes_on_end: false,
        })
    }

    /// Optional context prefix printed on the first line of emitted room messages.
    pub fn with_header(mut self, header: impl Into<String>) -> Self {
        let header = header.into();
        self.header = (!header.trim().is_empty()).then_some(header);
        self
    }

    /// When `true`, any buffered un-woken notes remaining at stream end are sent
    /// once as a `[room notes]` message instead of being discarded.
    pub fn with_flush_notes_on_end(mut self, flush: bool) -> Self {
        self.flush_notes_on_end = flush;
        self
    }

    fn format_trigger(trigger: &RoomWakeTrigger) -> String {
        match trigger {
            RoomWakeTrigger::DirectName { matched } => {
                format!("[room wake: direct name {matched:?}]")
            }
            RoomWakeTrigger::TurnCue { matched } => {
                format!("[room wake: turn cue {matched:?}]")
            }
            RoomWakeTrigger::FollowUp { elapsed_s } => {
                format!("[room wake: follow-up +{elapsed_s:.1}s]")
            }
        }
    }

    fn send_literal(&self, text: &str) -> Result<()> {
        self.message.send(&crate::message::SendOptions {
            from: &self.from,
            to: &self.to,
            text,
        })?;
        Ok(())
    }
}

impl RoomTableSink for MessageRoomTableSink {
    fn on_wake(&mut self, batch: RoomWakeBatch) -> Result<()> {
        let transcript = batch.format_transcript();
        if transcript.trim().is_empty() {
            return Ok(());
        }
        let mut body = String::new();
        if let Some(header) = &self.header {
            body.push_str(header);
            body.push('\n');
        }
        body.push_str(&Self::format_trigger(&batch.trigger));
        body.push('\n');
        body.push_str(&transcript);
        self.send_literal(&body)
    }

    fn on_notes_flush(&mut self, batch: RoomNotesBatch) -> Result<()> {
        if !self.flush_notes_on_end {
            return Ok(());
        }
        let transcript = batch.format_transcript();
        if transcript.trim().is_empty() {
            return Ok(());
        }
        let mut body = String::new();
        if let Some(header) = &self.header {
            body.push_str(header);
            body.push('\n');
        }
        body.push_str("[room notes]\n");
        body.push_str(&transcript);
        self.send_literal(&body)
    }
}

#[derive(Clone, Debug)]
struct ActiveFloor {
    utc_ms: u64,
    speaker: Option<RoomSpeakerLabel>,
    bearing: Option<AudioBearing>,
}

/// Buffers single-stream room utterances into rolling notes and wakes only when
/// addressed by configured name, optional turn cue, or active interlocutor
/// follow-up within `follow_up_window_s`.
pub struct RoomTableCollector {
    cfg: RoomAddressingConfig,
    wake_tokens: Vec<(String, Vec<String>)>,
    cue_tokens: Vec<(String, Vec<String>)>,
    notes: VecDeque<RoomUtterance>,
    omitted_earlier: usize,
    active_floor: Option<ActiveFloor>,
}

impl RoomTableCollector {
    pub fn new(cfg: RoomAddressingConfig) -> Result<Self> {
        cfg.validate()?;
        let wake_tokens = compile_phrase_patterns(&cfg.wake_names);
        let cue_tokens = compile_phrase_patterns(&cfg.turn_cues);
        Ok(Self {
            cfg,
            wake_tokens,
            cue_tokens,
            notes: VecDeque::new(),
            omitted_earlier: 0,
            active_floor: None,
        })
    }

    pub fn config(&self) -> &RoomAddressingConfig {
        &self.cfg
    }

    /// Update addressing configuration live (e.g. changing character name or
    /// follow-up window) while preserving already-buffered room notes.
    pub fn set_config(&mut self, cfg: RoomAddressingConfig) -> Result<()> {
        cfg.validate()?;
        self.wake_tokens = compile_phrase_patterns(&cfg.wake_names);
        self.cue_tokens = compile_phrase_patterns(&cfg.turn_cues);
        self.cfg = cfg;
        self.enforce_capacity();
        Ok(())
    }

    pub fn buffered_len(&self) -> usize {
        self.notes.len()
    }

    pub fn omitted_earlier(&self) -> usize {
        self.omitted_earlier
    }

    /// Record that the listener just spoke at `utc_ms`, arming or refreshing
    /// the follow-up window for the active interlocutor (or opening the floor
    /// to the first non-overlap responder if the listener initiated the turn).
    pub fn note_self_spoke(&mut self, utc_ms: u64) {
        if self.cfg.follow_up_window_s <= 0.0 {
            self.active_floor = None;
            return;
        }
        match &mut self.active_floor {
            Some(floor) => {
                floor.utc_ms = floor.utc_ms.max(utc_ms);
            }
            None => {
                self.active_floor = Some(ActiveFloor {
                    utc_ms,
                    speaker: None,
                    bearing: None,
                });
            }
        }
    }

    /// Explicitly yield the conversational floor so subsequent table speech
    /// returns immediately to silent note-keeping until directly addressed.
    pub fn yield_floor(&mut self) {
        self.active_floor = None;
    }

    /// Drain accumulated room notes (for periodic journaling/summarization)
    /// without waking a spoken turn.
    pub fn drain_notes(&mut self) -> RoomNotesBatch {
        let utterances = self.notes.drain(..).collect();
        let omitted_earlier = std::mem::take(&mut self.omitted_earlier);
        RoomNotesBatch {
            utterances,
            omitted_earlier,
        }
    }

    /// Observe one completed [`RoomUtterance`], buffering it into rolling notes
    /// and returning [`RoomTableAction::Wake`] only when an addressing rule fires.
    pub fn observe(&mut self, utt: RoomUtterance) -> RoomTableAction {
        if utt.text.trim().is_empty() {
            return RoomTableAction::IgnoredEmpty;
        }

        let is_overlap = utt.speaker.is_overlap();
        let words = tokenize_words(&utt.text);

        let trigger =
            if (!is_overlap || self.cfg.allow_overlap_name_wake) && !self.wake_tokens.is_empty() {
                match_phrase_tokens(&words, &self.wake_tokens)
                    .map(|matched| RoomWakeTrigger::DirectName { matched })
            } else {
                None
            }
            .or_else(|| {
                if !is_overlap && !self.cue_tokens.is_empty() {
                    match_phrase_tokens(&words, &self.cue_tokens)
                        .map(|matched| RoomWakeTrigger::TurnCue { matched })
                } else {
                    None
                }
            })
            .or_else(|| {
                if is_overlap {
                    None
                } else {
                    self.check_follow_up(&utt)
                }
            });

        // Expire stale floor state even when this utterance stays NoteOnly.
        if let Some(floor) = &self.active_floor {
            if let Some(delta_ms) = utt.utc_ms.checked_sub(floor.utc_ms) {
                if (delta_ms as f64) / 1000.0 > self.cfg.follow_up_window_s {
                    self.active_floor = None;
                }
            }
        }

        self.notes.push_back(utt);
        self.enforce_capacity();

        let Some(trigger) = trigger else {
            return RoomTableAction::NoteOnly;
        };

        let last_ref = self.notes.back().expect("just pushed utterance");
        if matches!(trigger, RoomWakeTrigger::FollowUp { .. })
            && last_ref.sub_turns.len() > 1
            && self
                .active_floor
                .as_ref()
                .is_some_and(|floor| floor.speaker.is_some())
        {
            self.active_floor.as_mut().unwrap().utc_ms = last_ref.utc_ms;
        } else if self.cfg.follow_up_window_s > 0.0 && !last_ref.speaker.is_overlap() {
            let floor_bearing = if last_ref.sub_turns.len() <= 1 {
                last_ref.bearing
            } else {
                None
            };
            self.active_floor = Some(ActiveFloor {
                utc_ms: last_ref.utc_ms,
                speaker: Some(last_ref.speaker.clone()),
                bearing: floor_bearing,
            });
        } else if self.cfg.follow_up_window_s <= 0.0 {
            self.active_floor = None;
        }

        let utterances = self.notes.drain(..).collect();
        let omitted_earlier = std::mem::take(&mut self.omitted_earlier);
        RoomTableAction::Wake(RoomWakeBatch {
            trigger,
            utterances,
            omitted_earlier,
        })
    }

    fn enforce_capacity(&mut self) {
        while self.notes.len() > self.cfg.max_buffered_notes {
            self.notes.pop_front();
            self.omitted_earlier += 1;
        }
    }

    fn check_follow_up(&self, utt: &RoomUtterance) -> Option<RoomWakeTrigger> {
        if self.cfg.follow_up_window_s <= 0.0 {
            return None;
        }
        let floor = self.active_floor.as_ref()?;
        let delta_ms = utt.utc_ms.checked_sub(floor.utc_ms)?;
        let elapsed_s = (delta_ms as f64) / 1000.0;
        if elapsed_s > self.cfg.follow_up_window_s {
            return None;
        }
        if self.cfg.follow_up_any_speaker {
            return Some(RoomWakeTrigger::FollowUp { elapsed_s });
        }
        let Some(target) = &floor.speaker else {
            // Listener initiated the floor; first non-overlap responder wakes.
            return Some(RoomWakeTrigger::FollowUp { elapsed_s });
        };
        if speaker_matches_floor(target, floor.bearing, utt, self.cfg.follow_up_bearing_rad) {
            Some(RoomWakeTrigger::FollowUp { elapsed_s })
        } else {
            None
        }
    }
}

fn speaker_matches_floor(
    target: &RoomSpeakerLabel,
    target_bearing: Option<AudioBearing>,
    utt: &RoomUtterance,
    bearing_tol_rad: f32,
) -> bool {
    // Only use seat bearing for anonymous fallback when the incoming utterance
    // is single-speaker (multi-speaker segments carry a blended bearing).
    let single_speaker_bearing = if utt.sub_turns.len() <= 1 {
        utt.bearing
    } else {
        None
    };
    let label_matches = |cand: &RoomSpeakerLabel| -> bool {
        if cand.is_overlap() || target.is_overlap() {
            return false;
        }
        if !matches!(target, RoomSpeakerLabel::Unattributed { .. })
            && !matches!(cand, RoomSpeakerLabel::Unattributed { .. })
            && target.same_speaker_as(cand)
        {
            return true;
        }
        // Anonymous Guest or Unattributed utterances may fall back to seat-bearing
        // matching across split IDs only when both turns are single-speaker;
        // distinct Known people never match by angle, and two bearing-less
        // Unattributed turns never hijack follow-up.
        if !matches!(target, RoomSpeakerLabel::Known { .. })
            && !matches!(cand, RoomSpeakerLabel::Known { .. })
        {
            if let (Some(tb), Some(cb)) = (target_bearing, single_speaker_bearing) {
                return (tb.angle_radians - cb.angle_radians).abs() <= bearing_tol_rad;
            }
        }
        false
    };

    if label_matches(&utt.speaker) {
        return true;
    }
    utt.sub_turns.iter().any(|st| label_matches(&st.speaker))
}

fn format_room_batch(utterances: &[RoomUtterance], omitted_earlier: usize) -> String {
    let mut lines = Vec::with_capacity(utterances.len() + usize::from(omitted_earlier > 0));
    if omitted_earlier > 0 {
        lines.push(format!(
            "[... {omitted_earlier} earlier room utterance(s) omitted ...]"
        ));
    }
    for utt in utterances {
        lines.push(utt.format_line());
    }
    lines.join("\n")
}

/// Split text into lowercased Unicode alphanumeric word tokens.
/// Splitting on non-alphanumeric boundaries makes punctuation, extra whitespace,
/// and possessive `'s` / `’s` forms (`"Klara's"` -> `["klara", "s"]`) match
/// cleanly while rejecting inside-word substrings (`"klarabella"`).
fn tokenize_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn compile_phrase_patterns(phrases: &[String]) -> Vec<(String, Vec<String>)> {
    phrases
        .iter()
        .filter_map(|raw| {
            let trimmed = raw.trim();
            let toks = tokenize_words(trimmed);
            if toks.is_empty() {
                None
            } else {
                Some((trimmed.to_owned(), toks))
            }
        })
        .collect()
}

fn match_phrase_tokens(words: &[String], patterns: &[(String, Vec<String>)]) -> Option<String> {
    if words.is_empty() {
        return None;
    }
    for (label, pat) in patterns {
        let n = pat.len();
        if n == 0 || n > words.len() {
            continue;
        }
        if words.windows(n).any(|win| win == pat.as_slice()) {
            return Some(label.clone());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Voxtral Realtime + LoadedSpeakerBank + OnlineRoomDiarizer backend
// ---------------------------------------------------------------------------

#[cfg(feature = "discord-hearing")]
pub mod voxtral_room {
    use super::{
        AudioBearing, RoomHearBackend, RoomSpeakerLabel, RoomSubTurn, RoomUtteranceAnalysis,
    };
    use crate::discord::SpeakerAttribution;
    use crate::voice::{LoadedSpeakerBank, Voice, VOICEPRINT_FORMAT_VP03};
    use anyhow::{bail, ensure, Context, Result};
    use mary::models::voxtral::voiceprint::{
        AttributionConfig, DiarizerConfig, GuestClusterStats, OnlineRoomDiarizer, RoomSpeaker,
        VoiceprintCalibration, DEFAULT_ACTIVE_REL_RMS,
    };
    use std::borrow::Borrow;
    use std::sync::{Arc, Mutex};
    use triblespace::prelude::Id;

    /// Voxtral default streaming delay (ms).
    const DELAY_MS: usize = 480;
    /// 80 ms Voxtral encoder frame length at 16 kHz.
    const SAMPLES_PER_FRAME: usize = 1_280;
    /// Frame step in seconds (80 ms).
    const FRAME_STEP_S: f64 = 0.080;
    /// Minimum segment length in 80 ms frames (1.6 s) before running sliding
    /// sub-turn diarization to detect back-to-back speaker changes inside one
    /// continuous VAD window.
    pub const DEFAULT_MIN_SUBTURN_FRAMES: usize = 20;

    /// Compute active-speech frame mask from per-80ms-frame RMS values,
    /// matching `mary::models::voxtral::voiceprint::active_frame_mask`.
    pub fn active_mask_from_rms(rms: &[f32], n_frames: usize) -> Vec<bool> {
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
        let cutoff = DEFAULT_ACTIVE_REL_RMS * clip_rms;
        let mut mask: Vec<bool> = (0..n_frames)
            .map(|idx| rms.get(idx).copied().unwrap_or(0.0) >= cutoff)
            .collect();
        if !mask.iter().any(|&a| a) {
            mask.fill(true);
        }
        mask
    }

    /// Per-80ms-frame RMS values for a 16 kHz mono utterance.
    pub fn per_frame_rms_16k(pcm_16k: &[f32]) -> Vec<f32> {
        pcm_16k
            .chunks(SAMPLES_PER_FRAME)
            .map(super::frame_rms)
            .collect()
    }

    /// Pure CPU attribution + zero-enrollment guest diarization engine backed by
    /// the live `Voice` collection in `Storage`.
    ///
    /// Decoupled from GPU `mary::hear::Ears` so live bank hot-reload, open-world
    /// concurrent voiceprints, guest clustering, sub-turn splitting, and
    /// `promote_guest_to_person` can be tested directly against real piles.
    pub struct VoxtralRoomDiarizerEngine {
        storage: crate::storage::Storage,
        diarizer_cfg: DiarizerConfig,
        attribution_cfg: AttributionConfig,
        min_subturn_frames: usize,
        diarizer: Option<OnlineRoomDiarizer>,
        last_bank_count: Mutex<Option<usize>>,
    }

    impl VoxtralRoomDiarizerEngine {
        pub fn new(
            storage: crate::storage::Storage,
            diarizer_cfg: DiarizerConfig,
            attribution_cfg: AttributionConfig,
        ) -> Self {
            Self {
                storage,
                diarizer_cfg,
                attribution_cfg,
                min_subturn_frames: DEFAULT_MIN_SUBTURN_FRAMES,
                diarizer: None,
                last_bank_count: Mutex::new(None),
            }
        }

        pub fn with_min_subturn_frames(mut self, frames: usize) -> Self {
            self.min_subturn_frames = frames.max(1);
            self
        }

        /// Query the active enrolled `LoadedSpeakerBank` directly from `Storage`
        /// (stored-only Rank9 + residual), so enrollments and retirements take
        /// effect immediately on the next utterance without restarting.
        pub fn current_speaker_bank(&self) -> Option<Arc<LoadedSpeakerBank>> {
            let mut last = self
                .last_bank_count
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match Voice::with_storage(self.storage.clone()).load_speaker_bank() {
                Ok(noted) => {
                    let count = noted.value.len();
                    if *last != Some(count) {
                        for note in &noted.notes {
                            eprintln!("[hear::room] speaker bank note: {note}");
                        }
                        *last = Some(count);
                    }
                    (count > 0).then(|| Arc::new(noted.value))
                }
                Err(error) => {
                    if *last != Some(0) {
                        eprintln!(
                            "[hear::room] speaker bank unavailable (falling back to guest clustering): {error:#}"
                        );
                        *last = Some(0);
                    }
                    None
                }
            }
        }

        pub fn guest_stats(&self) -> Vec<GuestClusterStats> {
            self.diarizer
                .as_ref()
                .map(|d| d.guest_stats())
                .unwrap_or_default()
        }

        pub fn retire_guest(&mut self, guest_id: u32) -> bool {
            self.diarizer
                .as_mut()
                .is_some_and(|d| d.retire_guest(guest_id))
        }

        /// Promote an anonymous room guest cluster into a persistent `VP03`
        /// speaker voiceprint in the `Voice` collection for `person` using an
        /// explicit `min_score`, then retire the guest cluster.
        pub fn promote_guest_to_person(
            &mut self,
            guest_id: u32,
            person: Id,
            min_score: f32,
            extra_bg_clips: &[(&[f32], usize, Option<&[bool]>)],
        ) -> Result<Id> {
            ensure!(min_score.is_finite(), "min_score must be finite");
            let diarizer = self
                .diarizer
                .as_mut()
                .context("no room guest clusters have been observed yet")?;
            let vp = diarizer.promote_guest_to_voiceprint(guest_id, extra_bg_clips)?;
            let bytes = vp.to_le_bytes();
            let id = Voice::with_storage(self.storage.clone()).enroll_voiceprint(
                person,
                bytes,
                f64::from(min_score),
                VOICEPRINT_FORMAT_VP03,
            )?;
            let _ = diarizer.retire_guest(guest_id);
            Ok(id)
        }

        /// Promote an anonymous room guest cluster into a persistent `VP03`
        /// speaker voiceprint using strict out-of-sample `min_score` calibration
        /// (`OnlineRoomDiarizer::promote_guest_to_voiceprint_calibrated`), then
        /// retire the guest cluster so subsequent speech matches `Known(person)`.
        pub fn promote_guest_to_person_calibrated(
            &mut self,
            guest_id: u32,
            person: Id,
            extra_bg_clips: &[(&[f32], usize, Option<&[bool]>)],
            pos_quantile: f32,
        ) -> Result<(Id, VoiceprintCalibration)> {
            let diarizer = self
                .diarizer
                .as_mut()
                .context("no room guest clusters have been observed yet")?;
            let (vp, cal) = diarizer.promote_guest_to_voiceprint_calibrated(
                guest_id,
                extra_bg_clips,
                pos_quantile,
            )?;
            let bytes = vp.to_le_bytes();
            let id = Voice::with_storage(self.storage.clone()).enroll_voiceprint(
                person,
                bytes,
                f64::from(cal.min_score),
                VOICEPRINT_FORMAT_VP03,
            )?;
            let _ = diarizer.retire_guest(guest_id);
            Ok((id, cal))
        }

        /// Attribute one utterance's `Vox_L16` frames: known-first via
        /// `LoadedSpeakerBank`, anonymous online guest clustering via
        /// `OnlineRoomDiarizer`, and sliding-window sub-turn splitting on long
        /// segments (`>= min_subturn_frames`).
        pub fn attribute_and_diarize(
            &mut self,
            frames: &mary::hear::ProsodyFrames,
            frame_rms: &[f32],
        ) -> Result<(RoomSpeakerLabel, Vec<RoomSubTurn>)> {
            self.attribute_and_diarize_with_bearing(frames, frame_rms, None)
        }

        /// Like [`Self::attribute_and_diarize`], forwarding an optional acoustic
        /// direction-of-arrival bearing into [`OnlineRoomDiarizer::assign_clip_with_bearing`].
        pub fn attribute_and_diarize_with_bearing(
            &mut self,
            frames: &mary::hear::ProsodyFrames,
            frame_rms: &[f32],
            bearing: Option<AudioBearing>,
        ) -> Result<(RoomSpeakerLabel, Vec<RoomSubTurn>)> {
            let bank = self.current_speaker_bank();
            self.attribute_and_diarize_with_bank_and_bearing(
                frames,
                frame_rms,
                bank.as_deref(),
                bearing,
            )
        }

        /// Attribute and diarize frames against an explicit [`LoadedSpeakerBank`]
        /// snapshot (or `None` for pure zero-enrollment guest clustering).
        pub fn attribute_and_diarize_with_bank(
            &mut self,
            frames: &mary::hear::ProsodyFrames,
            frame_rms: &[f32],
            bank: Option<&LoadedSpeakerBank>,
        ) -> Result<(RoomSpeakerLabel, Vec<RoomSubTurn>)> {
            self.attribute_and_diarize_with_bank_and_bearing(frames, frame_rms, bank, None)
        }

        /// Attribute and diarize frames against an explicit [`LoadedSpeakerBank`]
        /// snapshot with optional direction-of-arrival fusion.
        pub fn attribute_and_diarize_with_bank_and_bearing(
            &mut self,
            frames: &mary::hear::ProsodyFrames,
            frame_rms: &[f32],
            bank: Option<&LoadedSpeakerBank>,
            bearing: Option<AudioBearing>,
        ) -> Result<(RoomSpeakerLabel, Vec<RoomSubTurn>)> {
            if frames.count == 0 || frames.dim == 0 {
                return Ok((
                    RoomSpeakerLabel::Unattributed {
                        reason: "no encoder frames".to_owned(),
                    },
                    Vec::new(),
                ));
            }
            self.ensure_diarizer(frames.dim, bank)?;
            let active = active_mask_from_rms(frame_rms, frames.count);

            if frames.count >= self.min_subturn_frames {
                let sub_turns = self.segment_sub_turns(frames, &active, bank)?;
                if sub_turns.len() > 1 {
                    let dominant = dominant_speaker(&sub_turns);
                    return Ok((dominant, sub_turns));
                }
                if let Some(only) = sub_turns.into_iter().next() {
                    // Single consistent speaker across the whole segment:
                    // keep full-clip known margin if bank identifies them.
                    if let Some(b) = bank {
                        if let SpeakerAttribution::Identified {
                            person,
                            label,
                            score,
                            margin,
                        } = b.attribute_frames(frames, Some(&active), self.attribution_cfg)?
                        {
                            let known = RoomSpeakerLabel::Known {
                                person,
                                label,
                                score,
                                margin,
                            };
                            let single = RoomSubTurn {
                                start_s: only.start_s,
                                end_s: only.end_s,
                                speaker: known.clone(),
                                frames: only.frames,
                            };
                            return Ok((known, vec![single]));
                        }
                    }
                    let primary = only.speaker.clone();
                    return Ok((primary, vec![only]));
                }
            }

            let label = self.assign_single_clip(frames, &active, bank, bearing)?;
            let sub_turn = RoomSubTurn {
                start_s: 0.0,
                end_s: frames.count as f64 * FRAME_STEP_S,
                speaker: label.clone(),
                frames: frames.count,
            };
            Ok((label, vec![sub_turn]))
        }

        fn ensure_diarizer(&mut self, dim: usize, bank: Option<&LoadedSpeakerBank>) -> Result<()> {
            if let Some(existing) = &self.diarizer {
                ensure!(
                    existing.dim() == dim,
                    "encoder frame dim {dim} does not match initialized diarizer dim {}",
                    existing.dim()
                );
                return Ok(());
            }
            let diarizer = match bank.and_then(|b| b.reference_bg_mean()) {
                Some(mean) if mean.len() == dim => {
                    OnlineRoomDiarizer::with_reference_mean(dim, self.diarizer_cfg.clone(), mean)?
                }
                _ => OnlineRoomDiarizer::new(dim, self.diarizer_cfg.clone())?,
            };
            self.diarizer = Some(diarizer);
            Ok(())
        }

        fn assign_single_clip(
            &mut self,
            frames: &mary::hear::ProsodyFrames,
            active: &[bool],
            bank: Option<&LoadedSpeakerBank>,
            bearing: Option<AudioBearing>,
        ) -> Result<RoomSpeakerLabel> {
            if let Some(b) = bank {
                if let SpeakerAttribution::Identified {
                    person,
                    label,
                    score,
                    margin,
                } = b.attribute_frames(frames, Some(active), self.attribution_cfg)?
                {
                    return Ok(RoomSpeakerLabel::Known {
                        person,
                        label,
                        score,
                        margin,
                    });
                }
            }
            let settled = bank.and_then(|b| b.settled_bank());
            let diarizer = self.diarizer.as_mut().expect("diarizer initialized");
            let bearing_rad = bearing.map(|b| b.angle_radians);
            let asgn = diarizer.assign_clip_with_bearing(
                &frames.frames,
                frames.count,
                Some(active),
                settled,
                bearing_rad,
            )?;
            Ok(map_room_speaker(
                asgn.speaker,
                asgn.score,
                asgn.created_guest,
                bank,
            ))
        }

        fn segment_sub_turns(
            &mut self,
            frames: &mary::hear::ProsodyFrames,
            active: &[bool],
            bank: Option<&LoadedSpeakerBank>,
        ) -> Result<Vec<RoomSubTurn>> {
            // Fast path: conflict-free bank (or empty bank) uses OnlineRoomDiarizer::segment_stream directly.
            if bank.is_none() || bank.is_some_and(|b| b.settled_bank().is_some()) {
                let settled = bank.and_then(|b| b.settled_bank());
                let diarizer = self.diarizer.as_mut().expect("diarizer initialized");
                let turns =
                    diarizer.segment_stream(&frames.frames, frames.count, Some(active), settled)?;
                return Ok(turns
                    .into_iter()
                    .map(|t| RoomSubTurn {
                        start_s: t.start_frame as f64 * FRAME_STEP_S,
                        end_s: t.end_frame as f64 * FRAME_STEP_S,
                        speaker: map_room_speaker(t.speaker, t.mean_score, false, bank),
                        frames: t.end_frame.saturating_sub(t.start_frame),
                    })
                    .collect());
            }

            // Open-world concurrent-head path: attribute each sliding window through
            // LoadedSpeakerBank first so concurrent heads for one person never cancel.
            let b = bank.expect("open-world bank present");
            let count = frames.count;
            let dim = frames.dim;
            let win = self.diarizer_cfg.window_frames.min(count).max(1);
            let hop = self.diarizer_cfg.hop_frames.max(1);
            let mut merged: Vec<(usize, usize, RoomSpeakerLabel)> = Vec::new();
            let mut start = 0usize;
            while start < count {
                let end = (start + win).min(count);
                let len = end - start;
                let sub_active = &active[start..end];
                let has_speech = sub_active.iter().any(|&a| a);
                if has_speech
                    && (len >= self.diarizer_cfg.min_turn_frames.min(win) || merged.is_empty())
                {
                    let slice = &frames.frames[start * dim..end * dim];
                    let sub_pf = mary::hear::ProsodyFrames {
                        frames: slice.to_vec(),
                        count: len,
                        dim,
                    };
                    let spk = match b.attribute_frames(
                        &sub_pf,
                        Some(sub_active),
                        self.attribution_cfg,
                    )? {
                        SpeakerAttribution::Identified {
                            person,
                            label,
                            score,
                            margin,
                        } => RoomSpeakerLabel::Known {
                            person,
                            label,
                            score,
                            margin,
                        },
                        SpeakerAttribution::Unknown { .. } => {
                            let diarizer = self.diarizer.as_mut().expect("diarizer initialized");
                            let asgn = diarizer.assign_clip(slice, len, Some(sub_active), None)?;
                            map_room_speaker(asgn.speaker, asgn.score, asgn.created_guest, bank)
                        }
                    };
                    if let Some(prev) = merged.last_mut() {
                        if prev.2.same_speaker_as(&spk) && start <= prev.1 {
                            prev.1 = prev.1.max(end);
                        } else {
                            let mut adj_start = start;
                            if start < prev.1 {
                                let mid = (start + prev.1) / 2;
                                let split = mid.max(prev.0 + 1);
                                prev.1 = split;
                                adj_start = split;
                            }
                            if adj_start < end {
                                merged.push((adj_start, end, spk));
                            }
                        }
                    } else {
                        merged.push((start, end, spk));
                    }
                }
                if end == count {
                    break;
                }
                start += hop;
            }
            Ok(merged
                .into_iter()
                .map(|(s, e, speaker)| RoomSubTurn {
                    start_s: s as f64 * FRAME_STEP_S,
                    end_s: e as f64 * FRAME_STEP_S,
                    speaker,
                    frames: e.saturating_sub(s),
                })
                .collect())
        }
    }

    fn map_room_speaker(
        spk: RoomSpeaker,
        score: f32,
        created_guest: bool,
        bank: Option<&LoadedSpeakerBank>,
    ) -> RoomSpeakerLabel {
        match spk {
            RoomSpeaker::Known(key) => {
                if let Some((person, label)) = bank.and_then(|b| b.resolve_person(&key)) {
                    RoomSpeakerLabel::Known {
                        person,
                        label,
                        score: f64::from(score),
                        margin: None,
                    }
                } else {
                    RoomSpeakerLabel::Unattributed {
                        reason: format!("unknown bank key {key}"),
                    }
                }
            }
            RoomSpeaker::Guest(guest_id) => RoomSpeakerLabel::Guest {
                guest_id,
                score,
                is_new_guest: created_guest,
            },
        }
    }

    pub(super) fn dominant_speaker(sub_turns: &[RoomSubTurn]) -> RoomSpeakerLabel {
        let mut best_idx = 0usize;
        let mut best_frames = 0usize;
        for (idx, turn) in sub_turns.iter().enumerate() {
            let total: usize = sub_turns
                .iter()
                .filter(|other| other.speaker.same_speaker_as(&turn.speaker))
                .map(|other| other.frames)
                .sum();
            if total > best_frames {
                best_frames = total;
                best_idx = idx;
            }
        }
        sub_turns[best_idx].speaker.clone()
    }

    /// Pluggable speech-overlap gate evaluated over Voxtral Layer-16 frames
    /// (`[n_frames, 1280]`) collected during the single transcription pass.
    /// Implemented natively for `mary::models::voxtral::overlap::VoxtralOverlapDetector<B>`.
    pub trait RoomOverlapGate {
        fn check_l16(&self, frames: &[f32], n_frames: usize) -> Result<(bool, f32)>;
    }

    impl<B: mary::models::campplus::Backend> RoomOverlapGate
        for mary::models::voxtral::overlap::VoxtralOverlapDetector<B>
    {
        fn check_l16(&self, frames: &[f32], n_frames: usize) -> Result<(bool, f32)> {
            self.is_overlap(frames, n_frames)
        }
    }

    pub(super) fn transcribe_with_prosody(
        ears: &mary::hear::Ears,
        pcm_16k: &[f32],
    ) -> (String, mary::hear::ProsodyFrames) {
        let mut listening = Some(ears.listen_with_prosody(DELAY_MS));
        let mut text = String::new();
        let mut prosody_frames: Vec<f32> = Vec::new();
        let mut prosody_count = 0usize;
        let mut prosody_dim = 0usize;
        let mut append_pf = |pf: mary::hear::ProsodyFrames| {
            if pf.count > 0 && pf.dim > 0 {
                if prosody_dim == 0 {
                    prosody_dim = pf.dim;
                }
                if pf.dim == prosody_dim {
                    prosody_frames.extend_from_slice(&pf.frames);
                    prosody_count += pf.count;
                }
            }
        };

        let mut remaining = pcm_16k;
        while !remaining.is_empty() {
            let active = listening.as_mut().expect("active stream");
            if active.is_finished() {
                break;
            }
            if active.is_full() {
                let full = listening.take().expect("active stream");
                let (tail, pf) = full.finish_with_prosody();
                text.push_str(&tail);
                append_pf(pf);
                listening = Some(ears.listen_with_prosody(DELAY_MS));
                continue;
            }
            let room = active.room();
            let (now, later) = remaining.split_at(remaining.len().min(room));
            text.push_str(&active.push(now));
            let (pf, _) = active.drain_prosody_with_rms();
            append_pf(pf);
            remaining = later;
        }
        if let Some(active) = listening.take() {
            let (tail, pf) = active.finish_with_prosody();
            text.push_str(&tail);
            append_pf(pf);
        }

        (
            text.trim().to_owned(),
            mary::hear::ProsodyFrames {
                frames: prosody_frames,
                count: prosody_count,
                dim: prosody_dim,
            },
        )
    }

    pub(super) fn evaluate_overlap_gate(
        gate: &dyn RoomOverlapGate,
        pf: &mary::hear::ProsodyFrames,
    ) -> Result<Option<f32>> {
        if pf.count == 0 || pf.dim != mary::models::voxtral::overlap::OVERLAP_DIM {
            return Ok(None);
        }
        let (is_ovl, score) = gate.check_l16(&pf.frames, pf.count)?;
        Ok(is_ovl.then_some(score))
    }

    /// Live Voxtral Realtime NVFP4 room backend reusing any owned or borrowed
    /// `mary::hear::Ears` (zero second GPU weight copy) alongside
    /// [`VoxtralRoomDiarizerEngine`] and an optional [`RoomOverlapGate`].
    pub struct VoxtralRoomBackend<E> {
        ears: E,
        engine: VoxtralRoomDiarizerEngine,
        overlap: Option<Box<dyn RoomOverlapGate>>,
    }

    impl<E: Borrow<mary::hear::Ears>> VoxtralRoomBackend<E> {
        pub fn new(ears: E, engine: VoxtralRoomDiarizerEngine) -> Self {
            Self {
                ears,
                engine,
                overlap: None,
            }
        }

        /// Attach a native Voxtral L16 overlap gate (for example the strict
        /// room-wise 1% `VoxtralOverlapDetector`) so overlapping turns emit
        /// [`RoomSpeakerLabel::Overlap`] without creating phantom guests or
        /// mutating speaker prototypes.
        pub fn with_overlap_detector(mut self, detector: impl RoomOverlapGate + 'static) -> Self {
            self.overlap = Some(Box::new(detector));
            self
        }

        pub fn engine(&self) -> &VoxtralRoomDiarizerEngine {
            &self.engine
        }

        pub fn engine_mut(&mut self) -> &mut VoxtralRoomDiarizerEngine {
            &mut self.engine
        }
    }

    impl<E: Borrow<mary::hear::Ears>> RoomHearBackend for VoxtralRoomBackend<E> {
        fn process_utterance(
            &mut self,
            pcm_16k: &[f32],
            bearing: Option<AudioBearing>,
        ) -> Result<RoomUtteranceAnalysis> {
            if pcm_16k.is_empty() {
                bail!("room utterance PCM cannot be empty");
            }
            let frame_rms = per_frame_rms_16k(pcm_16k);
            let (text, pf) = transcribe_with_prosody(self.ears.borrow(), pcm_16k);
            if let Some(gate) = &self.overlap {
                if let Some(score) = evaluate_overlap_gate(gate.as_ref(), &pf)? {
                    return Ok(RoomUtteranceAnalysis {
                        text,
                        speaker: RoomSpeakerLabel::Overlap { score },
                        sub_turns: Vec::new(),
                    });
                }
            }
            let (speaker, sub_turns) = self
                .engine
                .attribute_and_diarize_with_bearing(&pf, &frame_rms, bearing)?;
            Ok(RoomUtteranceAnalysis {
                text,
                speaker,
                sub_turns,
            })
        }
    }
}

/// Whole-utterance CAM++ attribution with optional Voxtral transcription.
/// A bearing can help group anonymous clips but never supplies a name.
#[cfg(feature = "discord-hearing")]
pub mod campplus_room {
    use super::*;
    use crate::voice::{Voice, VOICEPRINT_FORMAT_CP01};
    use mary::models::campplus::{
        diarize::{Embedding, Speaker, SpeakerEmbedDiarizer},
        CampPlus,
    };
    use std::borrow::Borrow;

    pub struct CampPlusRoomDiarizerEngine {
        voice: Voice,
        guests: SpeakerEmbedDiarizer,
    }

    impl CampPlusRoomDiarizerEngine {
        pub fn new(storage: crate::storage::Storage) -> Self {
            Self {
                voice: Voice::with_storage(storage),
                // Frozen on AMI ES2004a and IS1009a.
                guests: SpeakerEmbedDiarizer::new(0.63).expect("valid CAM++ cutoff"),
            }
        }

        pub fn assign(
            &mut self,
            clip: &Embedding,
            bearing: Option<AudioBearing>,
        ) -> Result<RoomSpeakerLabel> {
            let bank = self.voice.load_campplus_bank()?;
            for note in bank.notes {
                eprintln!("[hear::room] {note}");
            }
            if let Some((person, score, margin)) = bank.value.identify(clip) {
                let label =
                    crate::relations::Relations::with_storage(self.voice.storage_handle().clone())
                        .label(person)
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("{person:x}")[..8].to_owned());
                return Ok(RoomSpeakerLabel::Known {
                    person,
                    label,
                    score: score.into(),
                    margin: margin.map(f64::from),
                });
            }
            let assignment = self.guests.assign(clip, bearing.map(|b| b.angle_radians))?;
            let Speaker::Guest(guest_id) = assignment.speaker else {
                anyhow::bail!("unexpected named speaker in anonymous CAM++ clusters");
            };
            Ok(RoomSpeakerLabel::Guest {
                guest_id,
                score: assignment.score.unwrap_or_default(),
                is_new_guest: assignment.created_guest,
            })
        }

        /// Match an utterance against enrolled Voice profiles or existing anonymous
        /// guests without mutating prototypes or creating a new guest cluster.
        pub fn match_existing(
            &self,
            clip: &Embedding,
            bearing: Option<AudioBearing>,
        ) -> Result<Option<RoomSpeakerLabel>> {
            let bank = self.voice.load_campplus_bank()?;
            for note in bank.notes {
                eprintln!("[hear::room] {note}");
            }
            if let Some((person, score, margin)) = bank.value.identify(clip) {
                let label =
                    crate::relations::Relations::with_storage(self.voice.storage_handle().clone())
                        .label(person)
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| format!("{person:x}")[..8].to_owned());
                return Ok(Some(RoomSpeakerLabel::Known {
                    person,
                    label,
                    score: score.into(),
                    margin: margin.map(f64::from),
                }));
            }
            match self
                .guests
                .match_existing(clip, bearing.map(|b| b.angle_radians))
            {
                Some((Speaker::Guest(guest_id), score)) => Ok(Some(RoomSpeakerLabel::Guest {
                    guest_id,
                    score,
                    is_new_guest: false,
                })),
                _ => Ok(None),
            }
        }

        /// Publish the exact cluster center before dropping the anonymous label.
        /// Only Voice owns known identities, so retirement takes effect immediately.
        pub fn promote_guest_to_person(
            &mut self,
            guest_id: u32,
            person: Id,
            min_score: f32,
        ) -> Result<Id> {
            let center = self
                .guests
                .guest_center(guest_id)
                .context("unknown CAM++ guest")?;
            let bytes = center
                .as_array()
                .iter()
                .flat_map(|x| x.to_le_bytes())
                .collect();
            let id = self.voice.enroll_voiceprint(
                person,
                bytes,
                min_score.into(),
                VOICEPRINT_FORMAT_CP01,
            )?;
            self.guests.retire_guest(guest_id);
            Ok(id)
        }
    }

    impl CampPlusRoomDiarizerEngine {
        /// Assign one or more Layer-2 [`mary::models::campplus::diarize::SplitTurn`]s
        /// chronologically. Single-turn utterances forward `bearing` and return
        /// an empty `sub_turns` list; multi-turn splits omit the segment-wide
        /// blended `bearing` so one speaker's seat never biases another's sub-turn,
        /// emit ordered [`RoomSubTurn`] spans, and select the duration-dominant
        /// speaker as the utterance's primary label.
        pub fn assign_split_turns(
            &mut self,
            turns: &[mary::models::campplus::diarize::SplitTurn],
            bearing: Option<AudioBearing>,
            min_enroll_s: f32,
        ) -> Result<(RoomSpeakerLabel, Vec<RoomSubTurn>)> {
            ensure!(
                !turns.is_empty(),
                "assign_split_turns requires at least one turn"
            );
            let mut assign_one = |emb: &Embedding,
                                  sub_bearing: Option<AudioBearing>,
                                  dur_s: f32|
             -> Result<RoomSpeakerLabel> {
                if min_enroll_s > 0.0 && dur_s < min_enroll_s {
                    Ok(self.match_existing(emb, sub_bearing)?.unwrap_or_else(|| {
                        RoomSpeakerLabel::Unattributed {
                            reason: "short utterance".to_owned(),
                        }
                    }))
                } else {
                    self.assign(emb, sub_bearing)
                }
            };
            if turns.len() == 1 {
                let dur_s = turns[0].end_sample.saturating_sub(turns[0].start_sample) as f32
                    / super::HEAR_RATE as f32;
                let speaker = assign_one(&turns[0].embedding, bearing, dur_s)?;
                return Ok((speaker, Vec::new()));
            }
            let mut sub_turns: Vec<RoomSubTurn> = Vec::with_capacity(turns.len());
            for turn in turns {
                let samples = turn.end_sample.saturating_sub(turn.start_sample);
                let dur_s = samples as f32 / super::HEAR_RATE as f32;
                let speaker = assign_one(&turn.embedding, None, dur_s)?;
                let start_s = turn.start_sample as f64 / super::HEAR_RATE as f64;
                let end_s = turn.end_sample as f64 / super::HEAR_RATE as f64;
                let frames = (samples / 1_280).max(1);
                if let Some(last) = sub_turns.last_mut() {
                    if !matches!(speaker, RoomSpeakerLabel::Unattributed { .. })
                        && last.speaker.same_speaker_as(&speaker)
                    {
                        last.end_s = end_s;
                        last.frames += frames;
                        continue;
                    }
                }
                sub_turns.push(RoomSubTurn {
                    start_s,
                    end_s,
                    speaker,
                    frames,
                });
            }
            if sub_turns.len() == 1 {
                return Ok((sub_turns.pop().unwrap().speaker, Vec::new()));
            }
            let primary = super::voxtral_room::dominant_speaker(&sub_turns);
            Ok((primary, sub_turns))
        }
    }

    /// Supply an existing Ears instance or omit transcription entirely.
    /// When both `ears` and an optional [`super::RoomOverlapGate`] are attached,
    /// `process_utterance` transcribes via `listen_with_prosody` first and skips
    /// CAM++ encoding and guest mutation whenever overlap is detected.
    ///
    /// By default, Layer-2 zero-silence speaker-turn splitting
    /// (`TurnSplitConfig::default()`) is enabled on VAD-segmented utterances so
    /// back-to-back multi-speaker stretches emit attributed [`RoomSubTurn`]s
    /// with zero extra backbone passes on short or unsplit monologues.
    pub struct CampPlusRoomBackend<E, C> {
        ears: Option<E>,
        encoder: C,
        engine: CampPlusRoomDiarizerEngine,
        overlap: Option<Box<dyn super::RoomOverlapGate>>,
        skip_empty_transcript_diarization: bool,
        min_guest_enroll_dur_s: f32,
        turn_split: Option<mary::models::campplus::diarize::TurnSplitConfig>,
    }

    impl<E, C> CampPlusRoomBackend<E, C> {
        pub fn new(ears: Option<E>, encoder: C, engine: CampPlusRoomDiarizerEngine) -> Self {
            Self {
                ears,
                encoder,
                engine,
                overlap: None,
                skip_empty_transcript_diarization: true,
                min_guest_enroll_dur_s: 0.0,
                turn_split: Some(mary::models::campplus::diarize::TurnSplitConfig::default()),
            }
        }

        /// Attach a Voxtral L16 overlap gate used when `ears` is present.
        pub fn with_overlap_detector(
            mut self,
            detector: impl super::RoomOverlapGate + 'static,
        ) -> Self {
            self.overlap = Some(Box::new(detector));
            self
        }

        /// Control whether utterances whose ASR transcript is empty skip CAM++
        /// encoding and guest creation when `ears` is attached (default: `true`).
        pub fn with_skip_empty_transcript_diarization(mut self, skip: bool) -> Self {
            self.skip_empty_transcript_diarization = skip;
            self
        }

        /// Require at least `secs` seconds of 16 kHz audio before minting a new
        /// anonymous guest cluster or mutating an existing guest prototype.
        /// Shorter utterances still match existing Known/Guest speakers read-only,
        /// falling back to `Unattributed` while preserving their transcript.
        pub fn with_min_guest_enroll_dur_s(mut self, secs: f32) -> Result<Self> {
            ensure!(
                secs.is_finite() && secs >= 0.0,
                "min_guest_enroll_dur_s must be finite and nonnegative"
            );
            self.min_guest_enroll_dur_s = secs;
            Ok(self)
        }

        /// Configure or disable (`None`) Layer-2 zero-silence speaker-turn
        /// splitting over single-pass CAM++ sliding windows.
        pub fn with_turn_splitting(
            mut self,
            cfg: Option<mary::models::campplus::diarize::TurnSplitConfig>,
        ) -> Result<Self> {
            if let Some(c) = cfg {
                c.validate()?;
            }
            self.turn_split = cfg;
            Ok(self)
        }

        pub fn engine_mut(&mut self) -> &mut CampPlusRoomDiarizerEngine {
            &mut self.engine
        }
    }

    /// One completed room segment, with encoder frames only for overlap detection.
    pub trait RoomTranscribe {
        fn transcribe_room(
            &self,
            samples: &[f32],
            prosody: bool,
        ) -> Result<(String, Option<mary::hear::ProsodyFrames>)>;
    }

    impl<E: Borrow<mary::hear::Ears>> RoomTranscribe for E {
        fn transcribe_room(
            &self,
            samples: &[f32],
            prosody: bool,
        ) -> Result<(String, Option<mary::hear::ProsodyFrames>)> {
            if prosody {
                let (text, frames) =
                    super::voxtral_room::transcribe_with_prosody(self.borrow(), samples);
                return Ok((text, Some(frames)));
            }
            let mut text = String::new();
            let mut remaining = samples;
            while !remaining.is_empty() {
                let mut stream = self.borrow().listen(480);
                let count = stream.room().min(remaining.len());
                ensure!(count > 0, "empty Voxtral stream capacity");
                text.push_str(&stream.push(&remaining[..count]));
                text.push_str(&stream.finish());
                remaining = &remaining[count..];
            }
            Ok((text.trim().to_owned(), None))
        }
    }

    impl RoomTranscribe for crate::hear::worker::Worker {
        fn transcribe_room(
            &self,
            samples: &[f32],
            prosody: bool,
        ) -> Result<(String, Option<mary::hear::ProsodyFrames>)> {
            let mut stream = self.listen(prosody)?;
            stream.push(samples)?;
            let output = stream.finish()?;
            Ok((output.text.trim().to_owned(), output.frames))
        }
    }

    impl<E: RoomTranscribe, B: mary::models::campplus::Backend> RoomHearBackend
        for CampPlusRoomBackend<E, CampPlus<B>>
    {
        fn process_utterance(
            &mut self,
            pcm_16k: &[f32],
            bearing: Option<AudioBearing>,
        ) -> Result<RoomUtteranceAnalysis> {
            ensure!(!pcm_16k.is_empty(), "room utterance PCM cannot be empty");
            let assign_turns =
                |encoder: &CampPlus<B>,
                 engine: &mut CampPlusRoomDiarizerEngine,
                 min_enroll_s: f32,
                 turn_split: Option<mary::models::campplus::diarize::TurnSplitConfig>|
                 -> Result<(RoomSpeakerLabel, Vec<RoomSubTurn>)> {
                    if let Some(cfg) = turn_split {
                        let turns = encoder.split_turns(pcm_16k, cfg)?;
                        engine.assign_split_turns(&turns, bearing, min_enroll_s)
                    } else {
                        let clip = encoder.encode_pcm(pcm_16k)?;
                        let single = [mary::models::campplus::diarize::SplitTurn {
                            start_sample: 0,
                            end_sample: pcm_16k.len(),
                            embedding: clip,
                        }];
                        engine.assign_split_turns(&single, bearing, min_enroll_s)
                    }
                };

            let mut text = String::new();
            if let Some(ears) = &self.ears {
                let (words, frames) = ears.transcribe_room(pcm_16k, self.overlap.is_some())?;
                text = words;
                if let (Some(gate), Some(pf)) = (&self.overlap, frames) {
                    if let Some(score) =
                        super::voxtral_room::evaluate_overlap_gate(gate.as_ref(), &pf)?
                    {
                        return Ok(RoomUtteranceAnalysis {
                            text,
                            speaker: RoomSpeakerLabel::Overlap { score },
                            sub_turns: Vec::new(),
                        });
                    }
                }
                if self.skip_empty_transcript_diarization && text.is_empty() {
                    return Ok(RoomUtteranceAnalysis {
                        text,
                        speaker: RoomSpeakerLabel::Unattributed {
                            reason: "empty transcript".to_owned(),
                        },
                        sub_turns: Vec::new(),
                    });
                }
            }
            let (speaker, sub_turns) = assign_turns(
                &self.encoder,
                &mut self.engine,
                self.min_guest_enroll_dur_s,
                self.turn_split,
            )?;
            Ok(RoomUtteranceAnalysis {
                text,
                speaker,
                sub_turns,
            })
        }
    }
}

#[cfg(feature = "discord-hearing")]
pub use campplus_room::{CampPlusRoomBackend, CampPlusRoomDiarizerEngine};
#[cfg(feature = "discord-hearing")]
pub use voxtral_room::RoomOverlapGate;

/// Native Burn Silero VAD v5 streaming room segmenter over 16 kHz resampled
/// audio, emitting exact padded [`RoomVadSegment`] slices with `forced_split`
/// provenance and zero ONNX runtime dependency.
#[cfg(feature = "discord-hearing")]
pub mod silero_room {
    use super::{resample_24k_to_16k, RoomSegmenter, RoomVadSegment, HEAR_RATE};
    use anyhow::Result;
    use mary::models::silero_vad::{
        SileroSegment, SileroSegmenter, SileroSegmenterConfig, SileroVad, SileroVadState,
        CHUNK_SAMPLES, SAMPLE_RATE,
    };
    use std::collections::VecDeque;

    /// Strictly causal, bounded pre-gain for the samples shown to Silero.
    ///
    /// [`SileroRoomSegmenter`] always retains the original PCM in its ring, so
    /// downstream transcription and speaker encoding never see this transform.
    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct CausalRoomAgcConfig {
        pub max_gain_db: f32,
        pub target_rms_dbfs: f32,
        pub noise_gate_dbfs: f32,
        pub attack_ms: f32,
        pub release_ms: f32,
        pub limiter: f32,
    }

    impl Default for CausalRoomAgcConfig {
        fn default() -> Self {
            Self {
                max_gain_db: 24.0,
                target_rms_dbfs: -24.0,
                noise_gate_dbfs: -64.0,
                attack_ms: 100.0,
                release_ms: 4_000.0,
                limiter: 0.95,
            }
        }
    }

    impl CausalRoomAgcConfig {
        fn validate(self) -> Result<Self> {
            anyhow::ensure!(
                self.max_gain_db.is_finite() && (0.0..=48.0).contains(&self.max_gain_db),
                "max_gain_db must be finite and inside [0, 48]"
            );
            anyhow::ensure!(
                self.target_rms_dbfs.is_finite() && self.target_rms_dbfs <= 0.0,
                "target_rms_dbfs must be finite and nonpositive"
            );
            anyhow::ensure!(
                self.noise_gate_dbfs.is_finite() && self.noise_gate_dbfs <= 0.0,
                "noise_gate_dbfs must be finite and nonpositive"
            );
            anyhow::ensure!(
                self.attack_ms.is_finite() && self.attack_ms > 0.0,
                "attack_ms must be finite and positive"
            );
            anyhow::ensure!(
                self.release_ms.is_finite() && self.release_ms > 0.0,
                "release_ms must be finite and positive"
            );
            anyhow::ensure!(
                self.limiter.is_finite() && self.limiter > 0.0 && self.limiter <= 1.0,
                "limiter must be finite and inside (0, 1]"
            );
            Ok(self)
        }
    }

    struct CausalRoomAgc {
        config: CausalRoomAgcConfig,
        envelope: f32,
    }

    impl CausalRoomAgc {
        fn new(config: CausalRoomAgcConfig) -> Result<Self> {
            Ok(Self {
                config: config.validate()?,
                envelope: 0.0,
            })
        }

        fn reset(&mut self) {
            self.envelope = 0.0;
        }

        fn process_512(&mut self, frame: &mut [f32; CHUNK_SAMPLES]) {
            let rms = (frame.iter().map(|sample| sample * sample).sum::<f32>()
                / CHUNK_SAMPLES as f32)
                .sqrt();
            let gate = 10.0f32.powf(self.config.noise_gate_dbfs / 20.0);
            let chunk_ms = CHUNK_SAMPLES as f32 * 1_000.0 / SAMPLE_RATE as f32;
            if rms <= gate {
                self.envelope *= (-chunk_ms / self.config.release_ms).exp();
                return;
            }
            let tau_ms = if rms > self.envelope {
                self.config.attack_ms
            } else {
                self.config.release_ms
            };
            let alpha = (-chunk_ms / tau_ms).exp();
            self.envelope = if self.envelope == 0.0 {
                rms
            } else {
                alpha * self.envelope + (1.0 - alpha) * rms
            };
            let target = 10.0f32.powf(self.config.target_rms_dbfs / 20.0);
            let max_gain = 10.0f32.powf(self.config.max_gain_db / 20.0);
            let gain = (target / self.envelope.max(1.0e-9)).clamp(1.0, max_gain);
            let limit = self.config.limiter;
            for sample in frame {
                *sample = limit * ((*sample * gain) / limit).tanh();
            }
        }
    }

    pub struct SileroRoomSegmenter<B: mary::models::campplus::Backend> {
        vad: SileroVad<B>,
        state: SileroVadState<B>,
        segmenter: SileroSegmenter,
        pending_16k: VecDeque<f32>,
        ring_16k: VecDeque<f32>,
        ring_start_sample: u64,
        ring_cap_samples: usize,
        in_speech: bool,
        agc: Option<CausalRoomAgc>,
    }

    impl<B: mary::models::campplus::Backend> SileroRoomSegmenter<B> {
        /// Far-field room silence hysteresis (ms) validated across blind AMI meetings.
        pub const FAR_FIELD_MIN_SILENCE_MS: u32 = 350;
        /// Far-field speech padding (ms) validated across blind AMI meetings.
        pub const FAR_FIELD_SPEECH_PAD_MS: u32 = 120;

        /// Construct a [`SileroRoomSegmenter`] at the far-field room operating point
        /// (`min_silence_ms = 350`, `speech_pad_ms = 120`, wall-time causal pre-gain).
        pub fn far_field(vad: SileroVad<B>) -> Result<Self> {
            Self::new(
                vad,
                SileroSegmenterConfig {
                    min_silence_ms: Self::FAR_FIELD_MIN_SILENCE_MS,
                    speech_pad_ms: Self::FAR_FIELD_SPEECH_PAD_MS,
                    ..SileroSegmenterConfig::default()
                },
            )?
            .with_agc(CausalRoomAgcConfig::default())
        }

        pub fn new(vad: SileroVad<B>, config: SileroSegmenterConfig) -> Result<Self> {
            let segmenter = SileroSegmenter::new(config)?;
            let state = vad.state();
            let cfg = segmenter.config();
            // Keep enough 16 kHz history to slice any active utterance plus
            // pre/post speech padding and hangover silence cleanly.
            let max_ms = u64::from(cfg.max_speech_ms)
                + u64::from(cfg.min_silence_ms)
                + 4 * u64::from(cfg.speech_pad_ms)
                + 2_000;
            let ring_cap_samples = ((max_ms * SAMPLE_RATE as u64) / 1_000) as usize;
            Ok(Self {
                vad,
                state,
                segmenter,
                pending_16k: VecDeque::with_capacity(CHUNK_SAMPLES * 2),
                ring_16k: VecDeque::with_capacity(ring_cap_samples.min(64_000)),
                ring_start_sample: 0,
                ring_cap_samples: ring_cap_samples.max(CHUNK_SAMPLES * 4),
                in_speech: false,
                agc: None,
            })
        }

        /// Apply bounded causal pre-gain only to the 512-sample frames passed
        /// into Silero. The raw samples retained for emitted segments are unchanged.
        pub fn with_agc(mut self, config: CausalRoomAgcConfig) -> Result<Self> {
            self.agc = Some(CausalRoomAgc::new(config)?);
            Ok(self)
        }

        pub fn reset(&mut self) {
            self.vad.reset(&mut self.state);
            self.segmenter.reset();
            self.pending_16k.clear();
            self.ring_16k.clear();
            self.ring_start_sample = 0;
            self.in_speech = false;
            if let Some(agc) = &mut self.agc {
                agc.reset();
            }
        }

        /// Feed 16 kHz mono PCM directly (used both internally after 24k->16k
        /// resampling and by callers with native 16 kHz streams).
        pub fn push_16k(
            &mut self,
            samples_16k: &[f32],
            on_segment: &mut dyn FnMut(RoomVadSegment),
        ) -> Result<()> {
            self.pending_16k.extend(samples_16k.iter().copied());
            let mut chunk = [0.0f32; CHUNK_SAMPLES];
            while self.pending_16k.len() >= CHUNK_SAMPLES {
                for slot in &mut chunk {
                    *slot = self.pending_16k.pop_front().expect("chunk len checked");
                }
                self.push_ring(&chunk);
                let mut vad_chunk = chunk;
                if let Some(agc) = &mut self.agc {
                    agc.process_512(&mut vad_chunk);
                }
                let prob = self.vad.step_512(&mut self.state, &vad_chunk)?;
                if prob >= self.segmenter.config().prob_on {
                    self.in_speech = true;
                }
                if let Some(seg) = self.segmenter.step(prob)? {
                    self.in_speech = false;
                    if let Some(emitted) = self.slice_segment(seg) {
                        on_segment(emitted);
                    }
                }
            }
            Ok(())
        }

        fn push_ring(&mut self, chunk: &[f32]) {
            self.ring_16k.extend(chunk.iter().copied());
            while self.ring_16k.len() > self.ring_cap_samples {
                self.ring_16k.pop_front();
                self.ring_start_sample += 1;
            }
        }

        fn slice_segment(&self, seg: SileroSegment) -> Option<RoomVadSegment> {
            let start = seg.start_sample.max(self.ring_start_sample);
            let ring_end = self.ring_start_sample + self.ring_16k.len() as u64;
            let end = seg.end_sample.min(ring_end);
            if end <= start {
                return None;
            }
            let rel_start = (start - self.ring_start_sample) as usize;
            let rel_end = (end - self.ring_start_sample) as usize;
            let mut samples = Vec::with_capacity(rel_end - rel_start);
            for idx in rel_start..rel_end {
                samples.push(self.ring_16k[idx]);
            }
            Some(RoomVadSegment {
                samples,
                rate: HEAR_RATE,
                start_s: start as f64 / HEAR_RATE as f64,
                end_s: end as f64 / HEAR_RATE as f64,
                forced_split: seg.forced_split,
            })
        }
    }

    impl<B: mary::models::campplus::Backend> RoomSegmenter for SileroRoomSegmenter<B> {
        fn reset_stream(&mut self) -> Result<()> {
            self.reset();
            Ok(())
        }
        fn in_speech(&self) -> bool {
            self.in_speech
        }

        fn push_24k(
            &mut self,
            samples_24k: &[f32],
            on_segment: &mut dyn FnMut(RoomVadSegment),
        ) -> Result<()> {
            let pcm_16k = resample_24k_to_16k(samples_24k);
            self.push_16k(&pcm_16k, on_segment)
        }

        fn flush(&mut self, on_segment: &mut dyn FnMut(RoomVadSegment)) -> Result<()> {
            if !self.pending_16k.is_empty() {
                let rem = self.pending_16k.len();
                let mut padded = [0.0f32; CHUNK_SAMPLES];
                for slot in padded.iter_mut().take(rem) {
                    *slot = self.pending_16k.pop_front().expect("pending len checked");
                }
                self.push_ring(&padded[..rem]);
                let mut vad_chunk = padded;
                if let Some(agc) = &mut self.agc {
                    agc.process_512(&mut vad_chunk);
                }
                let prob = self.vad.step_512(&mut self.state, &vad_chunk)?;
                if let Some(seg) = self.segmenter.step(prob)? {
                    self.in_speech = false;
                    if let Some(emitted) = self.slice_segment(seg) {
                        on_segment(emitted);
                    }
                }
            }
            self.in_speech = false;
            if let Some(seg) = self.segmenter.finish() {
                if let Some(emitted) = self.slice_segment(seg) {
                    on_segment(emitted);
                }
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn rms(samples: &[f32]) -> f32 {
            (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32)
                .sqrt()
        }

        #[test]
        fn causal_agc_bypasses_frames_below_its_noise_gate() {
            let mut agc = CausalRoomAgc::new(CausalRoomAgcConfig::default()).unwrap();
            let mut frame = [0.0003; CHUNK_SAMPLES];
            let original = frame;
            agc.process_512(&mut frame);
            assert_eq!(frame, original);
        }

        #[test]
        fn causal_agc_amplifies_low_speech_without_touching_the_source_copy() {
            let mut agc = CausalRoomAgc::new(CausalRoomAgcConfig::default()).unwrap();
            let source = std::array::from_fn::<_, CHUNK_SAMPLES, _>(|index| {
                if index % 2 == 0 {
                    0.003
                } else {
                    -0.003
                }
            });
            let mut vad_frame = source;
            agc.process_512(&mut vad_frame);
            assert!((rms(&source) - 0.003).abs() < 1.0e-8);
            assert!(rms(&vad_frame) > 0.03);
            assert!(rms(&vad_frame) < 0.06);
        }

        #[test]
        fn causal_agc_releases_envelope_during_below_gate_silence() {
            let mut agc = CausalRoomAgc::new(CausalRoomAgcConfig::default()).unwrap();
            let mut loud = [0.2f32; CHUNK_SAMPLES];
            agc.process_512(&mut loud);
            let after_loud = agc.envelope;
            assert!(after_loud > 0.15);

            // 10 seconds of silence below -64 dBFS must decay the envelope
            // without modifying below-gate samples.
            for _ in 0..312 {
                let mut quiet = [0.0002f32; CHUNK_SAMPLES];
                let original = quiet;
                agc.process_512(&mut quiet);
                assert_eq!(quiet, original);
            }
            assert!(agc.envelope < after_loud * 0.15);

            let mut soft_speech =
                std::array::from_fn::<_, CHUNK_SAMPLES, _>(
                    |i| {
                        if i % 2 == 0 {
                            0.003
                        } else {
                            -0.003
                        }
                    },
                );
            agc.process_512(&mut soft_speech);
            // Envelope decayed from 0.2 to ~0.0165 over 10 s silence, lifting 0.003 RMS > 3.5x.
            assert!(rms(&soft_speech) > 0.010);
        }
    }
}

#[cfg(feature = "discord-hearing")]
pub use silero_room::{CausalRoomAgcConfig, SileroRoomSegmenter};

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn resample_24k_to_16k_preserves_dc_inband_and_rejects_alias() {
        // Exact 3:2 frame ratio: 1920 @ 24 kHz -> 1280 @ 16 kHz.
        let dc = vec![0.42f32; soma_client::FRAME_SAMPLES];
        let dc_out = resample_24k_to_16k(&dc);
        assert_eq!(dc_out.len(), 1_280);
        let max_dc_err = dc_out
            .iter()
            .map(|&v| (v - 0.42).abs())
            .fold(0.0f32, f32::max);
        assert!(max_dc_err < 1e-4, "DC error too large: {max_dc_err}");

        // 1 kHz in-band tone preserved (> 0.99 RMS ratio in steady interior).
        let n_in = 4_800usize;
        let tone_1k: Vec<f32> = (0..n_in)
            .map(|i| (2.0 * PI * 1_000.0 * (i as f32) / 24_000.0).sin())
            .collect();
        let out_1k = resample_24k_to_16k(&tone_1k);
        assert_eq!(out_1k.len(), 3_200);
        let rms_in = frame_rms(&tone_1k[200..n_in - 200]);
        let rms_out = frame_rms(&out_1k[200..out_1k.len() - 200]);
        assert!(
            (rms_out / rms_in - 1.0).abs() < 0.01,
            "1 kHz passband ratio out of spec: {rms_out} vs {rms_in}"
        );

        // 10 kHz out-of-band alias tone (> 8 kHz Nyquist of 16 kHz) attenuated > 40 dB.
        let tone_10k: Vec<f32> = (0..n_in)
            .map(|i| (2.0 * PI * 10_000.0 * (i as f32) / 24_000.0).sin())
            .collect();
        let out_10k = resample_24k_to_16k(&tone_10k);
        let rms_10k_in = frame_rms(&tone_10k[200..n_in - 200]);
        let rms_10k_out = frame_rms(&out_10k[200..out_10k.len() - 200]);
        let atten_db = 20.0 * (rms_10k_in / rms_10k_out.max(1e-9)).log10();
        assert!(
            atten_db > 40.0,
            "10 kHz alias rejection too weak: {atten_db:.1} dB"
        );
    }

    #[test]
    fn bearing_accumulator_ignores_held_non_speech_and_averages_circularly() {
        let mut acc = BearingAccumulator::default();
        // Held non-speech angles must never contaminate the estimate.
        acc.observe(soma_client::audio_direction::Reading {
            angle_radians: 3.0,
            speech_detected: false,
            read_unix_s: 100.0,
        });
        assert!(acc.finish().is_none());

        // Non-finite angles must be ignored safely.
        acc.observe(soma_client::audio_direction::Reading {
            angle_radians: f32::NAN,
            speech_detected: true,
            read_unix_s: 100.1,
        });
        assert!(acc.finish().is_none());

        // Two readings symmetric around PI/4 (robot left +45 deg).
        acc.observe(soma_client::audio_direction::Reading {
            angle_radians: 0.70,
            speech_detected: true,
            read_unix_s: 101.0,
        });
        acc.observe(soma_client::audio_direction::Reading {
            angle_radians: 0.90,
            speech_detected: true,
            read_unix_s: 101.2,
        });
        let b = acc.take_finished().expect("bearing available");
        assert_eq!(b.samples, 2);
        assert!(b.front_back_ambiguous);
        assert!(
            (b.angle_radians - 0.80).abs() < 1e-3,
            "got {}",
            b.angle_radians
        );
        assert!(
            b.yaw_radians > 0.0,
            "angle < PI/2 must be positive left yaw"
        );
        assert!(b.format_short().contains("left"), "{}", b.format_short());
        assert!(
            acc.finish().is_none(),
            "take_finished must reset accumulator"
        );
    }

    struct CountingMockBackend {
        calls: usize,
        observed_rms: Vec<f32>,
        received_bearings: Vec<Option<AudioBearing>>,
    }

    impl RoomHearBackend for CountingMockBackend {
        fn process_utterance(
            &mut self,
            pcm_16k: &[f32],
            bearing: Option<AudioBearing>,
        ) -> Result<RoomUtteranceAnalysis> {
            self.calls += 1;
            self.observed_rms.push(frame_rms(pcm_16k));
            self.received_bearings.push(bearing);
            Ok(RoomUtteranceAnalysis {
                text: format!("utterance-{}", self.calls),
                speaker: RoomSpeakerLabel::Guest {
                    guest_id: self.calls as u32,
                    score: 0.5,
                    is_new_guest: true,
                },
                sub_turns: Vec::new(),
            })
        }
    }

    #[test]
    fn room_listener_captures_far_field_minus_48_dbfs_over_loopback_soma_http() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let base = format!("http://{addr}");

        // Build 24 kHz framed PCM stream:
        // 1) 1.0 s ambient noise (-68 dBFS)
        // 2) 0.96 s far-field speech (-48 dBFS, amp ~0.0056 -> RMS ~0.0040)
        // 3) 1.2 s ambient noise
        // 4) 0.96 s loud speech (-18 dBFS, amp ~0.18 -> RMS ~0.127)
        // 5) 1.2 s ambient noise
        let mut pcm_24k = Vec::<f32>::new();
        fn push_noise(out: &mut Vec<f32>, secs: f32) {
            let n = (secs * 24_000.0) as usize;
            for i in 0..n {
                let s = ((i as f32 * 0.37).sin() + (i as f32 * 1.13).cos()) * 0.00028;
                out.push(s);
            }
        }
        fn push_speech(out: &mut Vec<f32>, secs: f32, amp: f32) {
            let n = (secs * 24_000.0) as usize;
            for i in 0..n {
                let s = (2.0 * PI * 320.0 * (i as f32) / 24_000.0).sin() * amp;
                out.push(s);
            }
        }
        push_noise(&mut pcm_24k, 1.0);
        push_speech(&mut pcm_24k, 0.96, 0.0056);
        push_noise(&mut pcm_24k, 1.2);
        push_speech(&mut pcm_24k, 0.96, 0.18);
        push_noise(&mut pcm_24k, 1.2);

        let frames: Vec<Vec<u8>> = pcm_24k
            .chunks_exact(soma_client::FRAME_SAMPLES)
            .enumerate()
            .map(|(idx, chunk)| {
                let i16s: Vec<i16> = chunk
                    .iter()
                    .map(|&v| (v.clamp(-1.0, 1.0) * 32_767.0) as i16)
                    .collect();
                soma_client::encode_record(
                    idx as u64,
                    (idx * soma_client::FRAME_SAMPLES) as u64,
                    &i16s,
                )
            })
            .collect();
        let current_frame = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop_server = Arc::new(AtomicBool::new(false));

        let server_frame = Arc::clone(&current_frame);
        let server_stop = Arc::clone(&stop_server);
        let server = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut handlers = Vec::new();
            while !server_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let frames_clone = frames.clone();
                        let frame_counter = Arc::clone(&server_frame);
                        handlers.push(thread::spawn(move || {
                            let mut buf = [0u8; 1024];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            if req.starts_with(&format!("GET {} ", soma_client::capture_path())) {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\n{}: {}\r\n{}: {}\r\n{}: 0,0\r\nConnection: close\r\n\r\n",
                                    soma_client::CONTENT_TYPE,
                                    soma_client::FRAME_HEADER_HEADER,
                                    soma_client::FRAME_HEADER_LAYOUT,
                                    soma_client::FRAME_SAMPLES_HEADER,
                                    soma_client::FRAME_SAMPLES,
                                    soma_client::FRAME_START_HEADER,
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                for (idx, rec) in frames_clone.iter().enumerate() {
                                    frame_counter.store(idx, Ordering::Relaxed);
                                    if stream.write_all(rec).is_err() {
                                        break;
                                    }
                                    let _ = stream.flush();
                                }
                            } else if req.starts_with(&format!(
                                "GET {} ",
                                soma_client::audio_direction::PATH
                            )) {
                                let idx = frame_counter.load(Ordering::Relaxed);
                                let reading = if (12..=25).contains(&idx) {
                                    soma_client::audio_direction::Reading {
                                        angle_radians: 0.85,
                                        speech_detected: true,
                                        read_unix_s: 1_700_000_000.0 + idx as f64 * 0.08,
                                    }
                                } else if (39..=52).contains(&idx) {
                                    soma_client::audio_direction::Reading {
                                        angle_radians: 2.30,
                                        speech_detected: true,
                                        read_unix_s: 1_700_000_000.0 + idx as f64 * 0.08,
                                    }
                                } else {
                                    soma_client::audio_direction::Reading {
                                        angle_radians: 2.95,
                                        speech_detected: false,
                                        read_unix_s: 1_700_000_000.0 + idx as f64 * 0.08,
                                    }
                                };
                                let body = serde_json::to_string(&Some(reading)).unwrap();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        let backend = CountingMockBackend {
            calls: 0,
            observed_rms: Vec::new(),
            received_bearings: Vec::new(),
        };
        let cfg = RoomHearConfig {
            direction_poll_frames: 1,
            ..RoomHearConfig::default()
        };
        let mut room = RoomListener::new(cfg, backend).expect("create room listener");
        let stop = AtomicBool::new(false);
        let mut received = Vec::new();
        let count = room
            .run_soma_stream(&base, None, &stop, |utt| {
                received.push(utt);
                Ok(())
            })
            .expect("run soma room stream");
        stop_server.store(true, Ordering::Relaxed);
        let _ = server.join();

        assert_eq!(
            count, 2,
            "must capture both -48 dBFS far-field and -18 dBFS speech"
        );
        assert_eq!(received.len(), 2);
        // Far-field burst was boosted into Voxtral's sweet spot without clipping.
        assert!(
            received[0].input_rms < 0.008,
            "first burst must be quiet far-field"
        );
        assert!(
            received[0].normalized_rms > 0.04 && received[0].normalized_rms < 0.12,
            "far-field normalized RMS out of range: {}",
            received[0].normalized_rms
        );
        // Loud burst stayed unclipped and unattenuated.
        assert!(
            received[1].pcm_16k.iter().all(|&s| s.abs() <= 0.96),
            "normalized speech must never clip"
        );
        // Check DoA bearings: stale speech_detected=false angle must never leak.
        for utt in &received {
            if let Some(b) = utt.bearing {
                assert!(
                    (b.angle_radians - 2.95).abs() > 0.2,
                    "stale speech_detected=false angle 2.95 must never leak into bearing"
                );
            }
        }
        assert!(received[0].format_line().contains("Guest 1"));
    }

    fn make_test_utterance(
        utc_ms: u64,
        speaker: RoomSpeakerLabel,
        text: &str,
        bearing_rad: Option<f32>,
    ) -> RoomUtterance {
        RoomUtterance {
            utc_ms,
            start_s: (utc_ms as f64) / 1000.0,
            end_s: (utc_ms as f64) / 1000.0 + 1.2,
            dur_s: 1.2,
            forced_split: false,
            text: text.to_owned(),
            speaker,
            sub_turns: Vec::new(),
            bearing: bearing_rad.map(|angle_radians| AudioBearing {
                angle_radians,
                yaw_radians: FRAC_PI_2 - angle_radians,
                front_back_ambiguous: true,
                samples: 3,
                read_unix_s: (utc_ms as f64) / 1000.0,
            }),
            input_rms: 0.01,
            normalized_rms: 0.06,
            pcm_16k: Vec::new(),
        }
    }

    #[test]
    fn stream_sample_time_controls_follow_up_not_inference_completion() {
        struct Backend;
        impl RoomHearBackend for Backend {
            fn process_utterance(
                &mut self,
                _: &[f32],
                _: Option<AudioBearing>,
            ) -> Result<RoomUtteranceAnalysis> {
                Ok(RoomUtteranceAnalysis {
                    text: "reply".into(),
                    speaker: RoomSpeakerLabel::Guest {
                        guest_id: 1,
                        score: 0.9,
                        is_new_guest: false,
                    },
                    sub_turns: vec![],
                })
            }
        }
        let mut listener = RoomListener::new(Default::default(), Backend).unwrap();
        listener.stream_origin_ms = Some(1000);
        let mut cfg = RoomAddressingConfig::default();
        cfg.wake_names = vec!["Ada".into()];
        cfg.follow_up_window_s = 10.0;
        let mut collector = RoomTableCollector::new(cfg).unwrap();
        let mut utterance = |end: f64| {
            listener
                .finalize_segment(
                    RoomVadSegment {
                        samples: vec![0.1; HEAR_RATE],
                        rate: HEAR_RATE,
                        start_s: end - 1.0,
                        end_s: end,
                        forced_split: false,
                    },
                    None,
                )
                .unwrap()
                .unwrap()
        };
        let mut first = utterance(1.0);
        first.text = "Ada".into();
        assert_eq!(first.utc_ms, 2000);
        assert!(matches!(collector.observe(first), RoomTableAction::Wake(_)));
        // Both are processed immediately, but the samples are twenty seconds apart.
        assert_eq!(
            collector.observe(utterance(21.0)),
            RoomTableAction::NoteOnly
        );
        let mut direct = utterance(22.0);
        direct.text = "Ada".into();
        assert!(matches!(
            collector.observe(direct),
            RoomTableAction::Wake(_)
        ));
        // These historical sample times are far behind wall time: completion time cannot age them out.
        assert!(matches!(
            collector.observe(utterance(23.0)),
            RoomTableAction::Wake(_)
        ));
    }

    #[test]
    fn mixed_follow_up_retains_and_renews_floor() {
        let guest = |guest_id| RoomSpeakerLabel::Guest {
            guest_id,
            score: 0.9,
            is_new_guest: false,
        };
        let mut cfg = RoomAddressingConfig::default();
        cfg.wake_names = vec!["Ada".into()];
        cfg.follow_up_window_s = 10.0;
        let mut c = RoomTableCollector::new(cfg).unwrap();
        assert!(matches!(
            c.observe(make_test_utterance(0, guest(1), "Ada", Some(0.6))),
            RoomTableAction::Wake(_)
        ));
        let bearing = c.active_floor.as_ref().unwrap().bearing;
        let mut mixed = make_test_utterance(7500, guest(2), "yes", Some(2.2));
        mixed.sub_turns = vec![
            RoomSubTurn {
                start_s: 0.0,
                end_s: 4.0,
                speaker: guest(2),
                frames: 50,
            },
            RoomSubTurn {
                start_s: 4.0,
                end_s: 5.5,
                speaker: guest(1),
                frames: 19,
            },
        ];
        assert!(matches!(
            c.observe(mixed),
            RoomTableAction::Wake(RoomWakeBatch {
                trigger: RoomWakeTrigger::FollowUp { .. },
                ..
            })
        ));
        let floor = c.active_floor.as_ref().unwrap();
        assert_eq!(floor.utc_ms, 7500);
        assert_eq!(floor.bearing, bearing);
        assert!(floor.speaker.as_ref().unwrap().same_speaker_as(&guest(1)));
        assert_eq!(
            c.observe(make_test_utterance(11000, guest(2), "bystander", Some(2.2))),
            RoomTableAction::NoteOnly
        );
        assert!(matches!(
            c.observe(make_test_utterance(12000, guest(1), "reply", Some(0.6))),
            RoomTableAction::Wake(_)
        ));
        c.yield_floor();
        assert_eq!(
            c.observe(make_test_utterance(
                12500,
                guest(1),
                "new stream",
                Some(0.6)
            )),
            RoomTableAction::NoteOnly
        );
        c.note_self_spoke(20000);
        let mut first_reply = make_test_utterance(21000, guest(2), "first reply", Some(2.2));
        first_reply.sub_turns = vec![
            RoomSubTurn {
                start_s: 0.0,
                end_s: 4.0,
                speaker: guest(2),
                frames: 50,
            },
            RoomSubTurn {
                start_s: 4.0,
                end_s: 5.5,
                speaker: guest(1),
                frames: 19,
            },
        ];
        assert!(matches!(c.observe(first_reply), RoomTableAction::Wake(_)));
        // No previous speaker exists to retain. The existing primary-speaker
        // policy chooses Guest 2, rather than leaving an unlimited open floor.
        assert!(c
            .active_floor
            .as_ref()
            .unwrap()
            .speaker
            .as_ref()
            .unwrap()
            .same_speaker_as(&guest(2)));
        assert_eq!(
            c.observe(make_test_utterance(22000, guest(3), "stranger", None)),
            RoomTableAction::NoteOnly
        );
    }

    #[test]
    fn room_table_collector_buffers_table_chatter_and_wakes_on_configured_names() {
        let sam = RoomSpeakerLabel::Known {
            person: Id::new([0x11; 16]).unwrap(),
            label: "Sam".to_owned(),
            score: 0.85,
            margin: Some(0.25),
        };
        let guest1 = RoomSpeakerLabel::Guest {
            guest_id: 1,
            score: 0.72,
            is_new_guest: true,
        };
        let mut cfg = RoomAddressingConfig::default();
        cfg.wake_names = vec!["Ada".to_owned(), "Klara".to_owned(), "Müller".to_owned()];
        cfg.turn_cues = vec!["your turn".to_owned()];
        let mut collector = RoomTableCollector::new(cfg).expect("valid config");

        // Ordinary table chatter stays NoteOnly, including inside-word substring traps.
        assert_eq!(
            collector.observe(make_test_utterance(
                1_000,
                sam.clone(),
                "Okay, I check the lock on the shed door.",
                Some(0.6),
            )),
            RoomTableAction::NoteOnly
        );
        assert_eq!(
            collector.observe(make_test_utterance(
                3_000,
                guest1.clone(),
                "Did Klarabella leave the crowbar in the barn?",
                Some(2.2),
            )),
            RoomTableAction::NoteOnly
        );
        assert_eq!(collector.buffered_len(), 2);

        // Possessive character mention wakes once with the full accumulated transcript.
        let action = collector.observe(make_test_utterance(
            6_000,
            sam.clone(),
            "Alright, it's Klara's turn — what do your sensors pick up?",
            Some(0.6),
        ));
        let RoomTableAction::Wake(batch) = action else {
            panic!("expected Wake, got {action:?}");
        };
        assert_eq!(
            batch.trigger,
            RoomWakeTrigger::DirectName {
                matched: "Klara".to_owned()
            }
        );
        assert_eq!(batch.utterances.len(), 3);
        assert_eq!(batch.omitted_earlier, 0);
        let transcript = batch.format_transcript();
        assert!(transcript.contains("[Sam |"));
        assert!(transcript.contains("Klarabella"));
        assert!(transcript.contains("Klara's turn"));
        assert_eq!(collector.buffered_len(), 0);

        // Yield floor, then test Unicode wake name and multi-word turn cue.
        collector.yield_floor();
        let RoomTableAction::Wake(umlaut) = collector.observe(make_test_utterance(
            20_000,
            guest1.clone(),
            "Entschuldigung, Müller!",
            None,
        )) else {
            panic!("expected Unicode wake");
        };
        assert_eq!(
            umlaut.trigger,
            RoomWakeTrigger::DirectName {
                matched: "Müller".to_owned()
            }
        );

        collector.yield_floor();
        let RoomTableAction::Wake(cue) = collector.observe(make_test_utterance(
            40_000,
            guest1,
            "Okay — your   turn, go ahead!",
            None,
        )) else {
            panic!("expected turn cue wake");
        };
        assert_eq!(
            cue.trigger,
            RoomWakeTrigger::TurnCue {
                matched: "your turn".to_owned()
            }
        );
    }

    #[test]
    fn room_table_collector_follow_up_tracks_interlocutor_bearing_and_expiry() {
        let sam = RoomSpeakerLabel::Known {
            person: Id::new([0x22; 16]).unwrap(),
            label: "Sam".to_owned(),
            score: 0.9,
            margin: Some(0.3),
        };
        let friend = RoomSpeakerLabel::Known {
            person: Id::new([0x33; 16]).unwrap(),
            label: "Alex".to_owned(),
            score: 0.88,
            margin: Some(0.2),
        };
        let mut cfg = RoomAddressingConfig::default();
        cfg.wake_names = vec!["Ada".to_owned()];
        cfg.follow_up_window_s = 10.0;
        let mut collector = RoomTableCollector::new(cfg).expect("valid config");

        // Sam addresses Ada at t=10s; Ada answers at t=14s.
        assert!(matches!(
            collector.observe(make_test_utterance(
                10_000,
                sam.clone(),
                "Hey Ada, how loud is the fan?",
                Some(0.7),
            )),
            RoomTableAction::Wake(RoomWakeBatch {
                trigger: RoomWakeTrigger::DirectName { .. },
                ..
            })
        ));
        collector.note_self_spoke(14_000);

        // Distinct Known person sitting right beside Sam does NOT hijack follow-up.
        assert_eq!(
            collector.observe(make_test_utterance(
                16_000,
                friend.clone(),
                "Pass the salt please.",
                Some(0.72),
            )),
            RoomTableAction::NoteOnly
        );

        // Sam replies 5s after Ada spoke -> FollowUp wake, carrying Alex's intervening note.
        let RoomTableAction::Wake(follow) = collector.observe(make_test_utterance(
            19_000,
            sam.clone(),
            "And what about on the other side?",
            Some(2.1), // Known speaker still matches even after walking across the room.
        )) else {
            panic!("expected FollowUp wake for Sam");
        };
        assert!(matches!(
            follow.trigger,
            RoomWakeTrigger::FollowUp { elapsed_s } if (elapsed_s - 5.0).abs() < 1e-6
        ));
        assert_eq!(follow.utterances.len(), 2);

        // Past follow_up_window_s (19s + 11s = 30s), Sam returns to NoteOnly.
        assert_eq!(
            collector.observe(make_test_utterance(
                30_500,
                sam,
                "Back to talking with everyone.",
                Some(2.1),
            )),
            RoomTableAction::NoteOnly
        );

        // Anonymous Guest bearing follow-up: split guest ID at same chair wakes,
        // while a guest at the opposite side of the table stays NoteOnly.
        let g1 = RoomSpeakerLabel::Guest {
            guest_id: 1,
            score: 0.7,
            is_new_guest: true,
        };
        let g2 = RoomSpeakerLabel::Guest {
            guest_id: 2,
            score: 0.65,
            is_new_guest: true,
        };
        assert!(matches!(
            collector.observe(make_test_utterance(
                50_000,
                g1,
                "Ada, can you hear me?",
                Some(0.5),
            )),
            RoomTableAction::Wake(_)
        ));
        assert_eq!(
            collector.observe(make_test_utterance(
                53_000,
                g2.clone(),
                "Opposite chair chatter.",
                Some(2.6),
            )),
            RoomTableAction::NoteOnly
        );
        assert!(matches!(
            collector.observe(make_test_utterance(
                55_000,
                g2,
                "Same chair follow-up.",
                Some(0.65),
            )),
            RoomTableAction::Wake(RoomWakeBatch {
                trigger: RoomWakeTrigger::FollowUp { .. },
                ..
            })
        ));
    }

    #[test]
    fn room_table_collector_handles_overlap_empty_text_omission_and_config_update() {
        let mut cfg = RoomAddressingConfig::default();
        cfg.wake_names = vec!["Ada".to_owned()];
        cfg.turn_cues = vec!["your turn".to_owned()];
        cfg.max_buffered_notes = 2;
        cfg.allow_overlap_name_wake = false;
        let mut collector = RoomTableCollector::new(cfg.clone()).expect("valid config");

        // Empty/whitespace utterances are ignored cleanly.
        assert_eq!(
            collector.observe(make_test_utterance(
                1_000,
                RoomSpeakerLabel::Unattributed {
                    reason: "silence".to_owned()
                },
                "   ",
                None,
            )),
            RoomTableAction::IgnoredEmpty
        );
        assert_eq!(collector.buffered_len(), 0);

        // Overlap never triggers turn_cues or follow-up, and respects allow_overlap_name_wake=false.
        let ovl = RoomSpeakerLabel::Overlap { score: 0.91 };
        assert_eq!(ovl.display_name(), "Overlap");
        assert!(ovl.is_overlap());
        assert!(!ovl.same_speaker_as(&ovl));
        assert_eq!(
            collector.observe(make_test_utterance(
                2_000,
                ovl.clone(),
                "Ada your turn!",
                Some(1.0),
            )),
            RoomTableAction::NoteOnly
        );

        // Rolling capacity drops oldest and tracks omitted_earlier honestly.
        let g1 = RoomSpeakerLabel::Guest {
            guest_id: 1,
            score: 0.7,
            is_new_guest: true,
        };
        assert_eq!(
            collector.observe(make_test_utterance(3_000, g1.clone(), "Line two.", None)),
            RoomTableAction::NoteOnly
        );
        assert_eq!(
            collector.observe(make_test_utterance(4_000, g1.clone(), "Line three.", None)),
            RoomTableAction::NoteOnly
        );
        assert_eq!(collector.buffered_len(), 2);
        assert_eq!(collector.omitted_earlier(), 1);

        // Live config update preserves buffered notes and flips allow_overlap_name_wake.
        cfg.wake_names.push("Klara".to_owned());
        cfg.allow_overlap_name_wake = true;
        collector.set_config(cfg).expect("update config");
        assert_eq!(collector.buffered_len(), 2);
        assert_eq!(collector.omitted_earlier(), 1);

        let RoomTableAction::Wake(batch) = collector.observe(make_test_utterance(
            5_000,
            ovl,
            "Hey Klara, over here!",
            Some(1.2),
        )) else {
            panic!("expected overlap direct-name wake when enabled");
        };
        assert_eq!(batch.utterances.len(), 2);
        assert_eq!(batch.omitted_earlier, 2);
        let text = batch.format_transcript();
        assert!(text.starts_with("[... 2 earlier room utterance(s) omitted ...]"));
        assert!(text.contains("[Overlap |"));

        // drain_notes drains cleanly and resets omission count.
        assert_eq!(
            collector.observe(make_test_utterance(6_000, g1, "Quiet note.", None)),
            RoomTableAction::NoteOnly
        );
        let drained = collector.drain_notes();
        assert_eq!(drained.utterances.len(), 1);
        assert_eq!(drained.omitted_earlier, 0);
        assert_eq!(collector.buffered_len(), 0);
    }

    #[test]
    fn room_listener_soma_table_delivers_only_wakes_as_colony_messages() -> Result<()> {
        use crate::message::{ListOptions, Message};
        use crate::relations::{ProfileInput, Relations};
        use crate::storage::{initialize_signer, Storage};

        // 4 spaced 24 kHz speech bursts over loopback Soma HTTP:
        //   1: chatter (Guest 1, 0.85 rad) -> NoteOnly (buffered)
        //   2: addressed to Klara (Guest 1, 0.85 rad) -> DirectName wake (carries 1 + 2)
        //   3: follow-up (Guest 1, 0.85 rad) -> FollowUp wake
        //   4: bystander chatter (Guest 2, 2.30 rad) -> NoteOnly -> flushed at stream end
        let mut frames = Vec::new();
        let mut sample_index = 0u64;
        let bursts: &[(usize, usize)] = &[(10, 22), (38, 50), (66, 78), (94, 106)];
        for frame_idx in 0..124usize {
            let active = bursts.iter().any(|&(a, b)| (a..=b).contains(&frame_idx));
            let amp: f32 = if active { 0.14 } else { 0.0001 };
            let mut pcm = Vec::with_capacity(soma_client::FRAME_SAMPLES);
            for k in 0..soma_client::FRAME_SAMPLES {
                let t = (sample_index + k as u64) as f32 / CAPTURE_RATE as f32;
                let s = (2.0 * std::f32::consts::PI * 330.0 * t).sin() * amp;
                pcm.push((s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16);
            }
            frames.push(soma_client::encode_record(
                frame_idx as u64,
                sample_index,
                &pcm,
            ));
            sample_index += soma_client::FRAME_SAMPLES as u64;
        }

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let base = format!("http://{addr}");
        listener.set_nonblocking(true)?;
        let stop_server = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop_server);
        let server_frame = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server = thread::spawn(move || {
            let mut handlers = Vec::new();
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let frames_clone = frames.clone();
                        let fc = Arc::clone(&server_frame);
                        handlers.push(thread::spawn(move || {
                            let mut buf = [0u8; 1024];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            let req = String::from_utf8_lossy(&buf[..n]);
                            if req.starts_with(&format!("GET {} ", soma_client::capture_path())) {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\n{}: {}\r\n{}: {}\r\n{}: 0,0\r\nConnection: close\r\n\r\n",
                                    soma_client::CONTENT_TYPE,
                                    soma_client::FRAME_HEADER_HEADER,
                                    soma_client::FRAME_HEADER_LAYOUT,
                                    soma_client::FRAME_SAMPLES_HEADER,
                                    soma_client::FRAME_SAMPLES,
                                    soma_client::FRAME_START_HEADER,
                                );
                                let _ = stream.write_all(hdr.as_bytes());
                                for (idx, rec) in frames_clone.iter().enumerate() {
                                    fc.store(idx, Ordering::Relaxed);
                                    if stream.write_all(rec).is_err() {
                                        break;
                                    }
                                    let _ = stream.flush();
                                }
                            } else if req.starts_with(&format!(
                                "GET {} ",
                                soma_client::audio_direction::PATH
                            )) {
                                let idx = fc.load(Ordering::Relaxed);
                                let angle = if idx >= 90 { 2.30 } else { 0.85 };
                                let reading = soma_client::audio_direction::Reading {
                                    angle_radians: angle,
                                    speech_detected: true,
                                    read_unix_s: 1_700_000_000.0 + idx as f64 * 0.08,
                                };
                                let body = serde_json::to_string(&Some(reading)).unwrap();
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                    body.len(),
                                    body
                                );
                                let _ = stream.write_all(resp.as_bytes());
                            }
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for h in handlers {
                let _ = h.join();
            }
        });

        struct ScriptedTableBackend {
            idx: usize,
        }
        impl RoomHearBackend for ScriptedTableBackend {
            fn process_utterance(
                &mut self,
                _pcm_16k: &[f32],
                _bearing: Option<AudioBearing>,
            ) -> Result<RoomUtteranceAnalysis> {
                let (guest_id, text) = match self.idx {
                    0 => (1, "We should inspect the barn."),
                    1 => (1, "Klara, what do you notice?"),
                    2 => (1, "Look near the door."),
                    _ => (2, "Pass the dice please."),
                };
                self.idx += 1;
                Ok(RoomUtteranceAnalysis {
                    text: text.to_owned(),
                    speaker: RoomSpeakerLabel::Guest {
                        guest_id,
                        score: 0.9,
                        is_new_guest: self.idx == 1 || guest_id == 2,
                    },
                    sub_turns: Vec::new(),
                })
            }
        }

        let dir = tempfile::tempdir()?;
        let pile = dir.path().join("room-table.pile");
        let key = dir.path().join("room-table.key");
        std::fs::File::create(&pile)?;
        initialize_signer(&pile, Some(&key))?;
        let storage = Storage::new(pile, Some(key));
        let relations = Relations::with_storage(storage.clone());
        relations.add(
            ProfileInput {
                label: "room-ear".to_owned(),
                ..Default::default()
            },
            None,
            &[],
        )?;
        relations.add(
            ProfileInput {
                label: "table-listener".to_owned(),
                ..Default::default()
            },
            None,
            &[],
        )?;

        let cfg = RoomHearConfig {
            poll_direction: false,
            ..RoomHearConfig::default()
        };
        let room = RoomListener::new(cfg, ScriptedTableBackend { idx: 0 })?;
        let mut addr_cfg = RoomAddressingConfig::default();
        addr_cfg.wake_names = vec!["Klara".to_owned()];
        addr_cfg.follow_up_window_s = 15.0;
        let session = live::prepare_validated(
            storage.clone(),
            live::RoomHearingOptions {
                mic: live::RoomMicSource::Soma(base),
                from: "room-ear".into(),
                to: "table-listener".into(),
                header: "living-room table".into(),
                flush_notes_on_end: true,
                addressing: addr_cfg,
                transcribe: false,
                silero_vad: live::RoomHearingModelSource::PilePath("/synthetic/vad.pile".into()),
                campplus: live::RoomHearingModelSource::PilePath("/synthetic/camp.pile".into()),
                overlap: None,
                min_guest_enroll_dur_s: 0.0,
                reconnect_backoff_ms: 10,
            },
        )?;
        let stop = AtomicBool::new(false);
        let mut summary = live::RoomHearingHealth::default();
        live::run_until_with_listener(session, room, &stop, |health| {
            summary = health.clone();
            if health.utterances_observed >= 4 {
                stop.store(true, Ordering::Relaxed);
            }
        })?;
        stop_server.store(true, Ordering::Relaxed);
        let _ = server.join();

        assert_eq!(summary.utterances_observed, 4);
        assert_eq!(summary.wakes_emitted, 2);
        assert_eq!(summary.notes_flushed, 1);

        let inbox = Message::with_storage(storage).list(&ListOptions {
            reader: "table-listener",
            unread: true,
            limit: 10,
        })?;
        assert_eq!(inbox.entries.len(), 3);
        let texts: Vec<String> = inbox
            .entries
            .iter()
            .filter_map(|m| match &m.body {
                crate::message::MessageText::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| {
            t.contains("living-room table")
                && t.contains("[room wake: direct name \"Klara\"]")
                && t.contains("We should inspect the barn.")
                && t.contains("Klara, what do you notice?")
        }));
        assert!(texts
            .iter()
            .any(|t| { t.contains("[room wake: follow-up") && t.contains("Look near the door.") }));
        assert!(texts
            .iter()
            .any(|t| { t.contains("[room notes]") && t.contains("Pass the dice please.") }));
        Ok(())
    }

    /// The same table as over Soma HTTP, fed by the owner's organ instead: the
    /// capture records arrive as organ sessions, byte for byte the HTTP
    /// records. A session whose records break the body's clock ends like a
    /// dropped transport, and the next session is heard from its own start.
    #[test]
    fn room_listener_organ_table_delivers_wakes_and_recovers_from_a_broken_session() -> Result<()> {
        use crate::message::{ListOptions, Message};
        use crate::relations::{ProfileInput, Relations};
        use crate::storage::{initialize_signer, Storage};

        fn records(start_frame: u64, count: usize, bursts: &[(usize, usize)]) -> Vec<Vec<u8>> {
            let mut out = Vec::new();
            let mut sample_index = start_frame * soma_client::FRAME_SAMPLES as u64;
            for frame_idx in 0..count {
                let active = bursts.iter().any(|&(a, b)| (a..=b).contains(&frame_idx));
                let amp: f32 = if active { 0.14 } else { 0.0001 };
                let mut pcm = Vec::with_capacity(soma_client::FRAME_SAMPLES);
                for k in 0..soma_client::FRAME_SAMPLES {
                    let t = (sample_index + k as u64) as f32 / CAPTURE_RATE as f32;
                    let s = (2.0 * std::f32::consts::PI * 330.0 * t).sin() * amp;
                    pcm.push((s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16);
                }
                out.push(soma_client::encode_record(
                    start_frame + frame_idx as u64,
                    sample_index,
                    &pcm,
                ));
                sample_index += soma_client::FRAME_SAMPLES as u64;
            }
            out
        }

        struct Scripted(usize);
        impl RoomHearBackend for Scripted {
            fn process_utterance(
                &mut self,
                _pcm_16k: &[f32],
                _bearing: Option<AudioBearing>,
            ) -> Result<RoomUtteranceAnalysis> {
                let text = match self.0 {
                    0 => "We should inspect the barn.",
                    1 => "Klara, what do you notice?",
                    _ => "Look near the door.",
                };
                self.0 += 1;
                Ok(RoomUtteranceAnalysis {
                    text: text.to_owned(),
                    speaker: RoomSpeakerLabel::Guest {
                        guest_id: 1,
                        score: 0.9,
                        is_new_guest: self.0 == 1,
                    },
                    sub_turns: Vec::new(),
                })
            }
        }

        let dir = tempfile::tempdir()?;
        let pile = dir.path().join("room-organ.pile");
        let key = dir.path().join("room-organ.key");
        std::fs::File::create(&pile)?;
        initialize_signer(&pile, Some(&key))?;
        let storage = Storage::new(pile, Some(key));
        let relations = Relations::with_storage(storage.clone());
        for label in ["room-ear", "table-listener"] {
            relations.add(
                ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )?;
        }

        // Session 1: one chatter burst, then a record that skips a frame.
        // Session 2 starts later on the body's clock: the addressed line and a
        // follow-up.
        let (feed_tx, feed) = std::sync::mpsc::channel();
        let mut first = records(0, 40, &[(10, 22)]);
        first.push(records(41, 1, &[])[0].clone());
        let second = records(500, 80, &[(10, 22), (38, 50)]);
        let session = |order: u64, frames: Vec<Vec<u8>>| {
            let (tx, records) = std::sync::mpsc::channel();
            for record in frames {
                tx.send(live::MicRecord::Capture(record)).unwrap();
            }
            live::MicSession {
                sender: "robot".into(),
                order,
                records,
            }
        };
        // A reconnect: the second session arrives after the first is over
        // (a newer session queued beside an older one replaces it).
        feed_tx.send(session(0, first)).unwrap();
        let second = session(1, second);
        let _feeder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            feed_tx.send(second).unwrap();
            feed_tx
        });

        let mut addressing = RoomAddressingConfig::default();
        addressing.wake_names = vec!["Klara".to_owned()];
        addressing.follow_up_window_s = 15.0;
        let session = live::prepare_validated(
            storage.clone(),
            live::RoomHearingOptions {
                mic: live::RoomMicSource::Organ {
                    sender: "robot".into(),
                },
                from: "room-ear".into(),
                to: "table-listener".into(),
                header: "living-room table".into(),
                flush_notes_on_end: false,
                addressing,
                transcribe: false,
                silero_vad: live::RoomHearingModelSource::PilePath("/synthetic/vad.pile".into()),
                campplus: live::RoomHearingModelSource::PilePath("/synthetic/camp.pile".into()),
                overlap: None,
                min_guest_enroll_dur_s: 0.0,
                reconnect_backoff_ms: 10,
            },
        )?
        .with_organ_feed(feed);
        let room = RoomListener::new(
            RoomHearConfig {
                poll_direction: false,
                ..RoomHearConfig::default()
            },
            Scripted(0),
        )?;
        let stop = AtomicBool::new(false);
        let mut summary = live::RoomHearingHealth::default();
        within_deadline(&stop, || {
            live::run_until_with_listener(session, room, &stop, |health| {
                summary = health.clone();
                if health.utterances_observed >= 3 {
                    stop.store(true, Ordering::Relaxed);
                }
            })
        })?;

        assert_eq!(summary.utterances_observed, 3);
        assert_eq!(summary.wakes_emitted, 2);
        assert!(
            summary.reconnects >= 1,
            "the broken session ended as a drop"
        );
        let inbox = Message::with_storage(storage).list(&ListOptions {
            reader: "table-listener",
            unread: true,
            limit: 10,
        })?;
        let texts: Vec<String> = inbox
            .entries
            .iter()
            .filter_map(|m| match &m.body {
                crate::message::MessageText::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts
            .iter()
            .any(|t| t.contains("[room wake: direct name \"Klara\"]")
                && t.contains("Klara, what do you notice?")));
        assert!(texts
            .iter()
            .any(|t| t.contains("[room wake: follow-up") && t.contains("Look near the door.")));
        Ok(())
    }

    /// Run `f` with `stop` set after 30 s if it has not returned, so a test
    /// whose expectation is never met fails instead of waiting forever.
    fn within_deadline<R>(stop: &AtomicBool, f: impl FnOnce() -> R) -> R {
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let until = std::time::Instant::now() + Duration::from_secs(30);
                while !done.load(Ordering::Relaxed) && std::time::Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(20));
                }
                stop.store(true, Ordering::Relaxed);
            });
            let result = f();
            done.store(true, Ordering::Relaxed);
            result
        })
    }

    /// Shared by the organ echo-gate tests: synthetic capture records with
    /// speech bursts, a storage with the two room personas, and the organ
    /// options.
    fn organ_records(start_frame: u64, count: usize, bursts: &[(usize, usize)]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let mut sample_index = start_frame * soma_client::FRAME_SAMPLES as u64;
        for frame_idx in 0..count {
            let active = bursts.iter().any(|&(a, b)| (a..=b).contains(&frame_idx));
            let amp: f32 = if active { 0.14 } else { 0.0001 };
            let mut pcm = Vec::with_capacity(soma_client::FRAME_SAMPLES);
            for k in 0..soma_client::FRAME_SAMPLES {
                let t = (sample_index + k as u64) as f32 / CAPTURE_RATE as f32;
                let s = (2.0 * std::f32::consts::PI * 330.0 * t).sin() * amp;
                pcm.push((s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16);
            }
            out.push(soma_client::encode_record(
                start_frame + frame_idx as u64,
                sample_index,
                &pcm,
            ));
            sample_index += soma_client::FRAME_SAMPLES as u64;
        }
        out
    }

    fn organ_room(
        name: &str,
        follow_up_window_s: f64,
    ) -> Result<(
        tempfile::TempDir,
        crate::storage::Storage,
        live::RoomHearingOptions,
    )> {
        use crate::relations::{ProfileInput, Relations};
        use crate::storage::{initialize_signer, Storage};
        let dir = tempfile::tempdir()?;
        let pile = dir.path().join(format!("{name}.pile"));
        let key = dir.path().join(format!("{name}.key"));
        std::fs::File::create(&pile)?;
        initialize_signer(&pile, Some(&key))?;
        let storage = Storage::new(pile, Some(key));
        let relations = Relations::with_storage(storage.clone());
        for label in ["room-ear", "table-listener"] {
            relations.add(
                ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )?;
        }
        let mut addressing = RoomAddressingConfig::default();
        addressing.wake_names = vec!["Klara".to_owned()];
        addressing.follow_up_window_s = follow_up_window_s;
        let options = live::RoomHearingOptions {
            mic: live::RoomMicSource::Organ {
                sender: "robot".into(),
            },
            from: "room-ear".into(),
            to: "table-listener".into(),
            header: "living-room table".into(),
            flush_notes_on_end: false,
            addressing,
            transcribe: false,
            silero_vad: live::RoomHearingModelSource::PilePath("/synthetic/vad.pile".into()),
            campplus: live::RoomHearingModelSource::PilePath("/synthetic/camp.pile".into()),
            overlap: None,
            min_guest_enroll_dur_s: 0.0,
            reconnect_backoff_ms: 10,
        };
        Ok((dir, storage, options))
    }

    struct Counting(Arc<std::sync::Mutex<Vec<String>>>);
    impl RoomHearBackend for Counting {
        fn process_utterance(
            &mut self,
            _pcm_16k: &[f32],
            _bearing: Option<AudioBearing>,
        ) -> Result<RoomUtteranceAnalysis> {
            let mut seen = self.0.lock().unwrap();
            let text = [
                "Pass the map.",
                "Sure, over here.",
                "Third line.",
                "Fourth.",
            ][seen.len().min(3)];
            seen.push(text.to_owned());
            Ok(RoomUtteranceAnalysis {
                text: text.to_owned(),
                speaker: RoomSpeakerLabel::Guest {
                    guest_id: 1,
                    score: 0.9,
                    is_new_guest: seen.len() == 1,
                },
                sub_turns: Vec::new(),
            })
        }
    }

    /// The body's own voice never reaches the room pipeline. Frames inside a
    /// played speaker span, and for the echo tail after it, are heard as
    /// silence, decided by their capture coordinates: here the stop arrives
    /// before the last frames of the span, as a delayed reader would see it,
    /// and those frames are still held. The played stop opens the floor, so
    /// the reply after it wakes as a follow-up.
    #[test]
    fn room_listener_organ_holds_the_bodys_own_voice_and_opens_the_floor() -> Result<()> {
        use soma_client::speaker::SpeakerChange;
        let f = soma_client::FRAME_SAMPLES as u64;
        let (_dir, storage, options) = organ_room("room-echo", 15.0)?;
        // Chatter 10..=22, our own voice 38..=50, a reply 70..=82.
        let records = organ_records(0, 110, &[(10, 22), (38, 50), (70, 82)]);
        let (tx, session_records) = std::sync::mpsc::channel();
        for (k, record) in records.into_iter().enumerate() {
            if k == 38 {
                tx.send(live::MicRecord::Speaker(SpeakerChange {
                    active: true,
                    at_sample: 38 * f,
                    played: false,
                    initial: false,
                }))
                .unwrap();
            }
            if k == 45 {
                tx.send(live::MicRecord::Speaker(SpeakerChange {
                    active: false,
                    at_sample: 51 * f,
                    played: true,
                    initial: false,
                }))
                .unwrap();
            }
            tx.send(live::MicRecord::Capture(record)).unwrap();
        }
        drop(tx);
        let (feed_tx, feed) = std::sync::mpsc::channel();
        feed_tx
            .send(live::MicSession {
                sender: "robot".into(),
                order: 0,
                records: session_records,
            })
            .unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let room = RoomListener::new(
            RoomHearConfig {
                poll_direction: false,
                ..RoomHearConfig::default()
            },
            Counting(seen.clone()),
        )?;
        let session = live::prepare_validated(storage.clone(), options)?.with_organ_feed(feed);
        let stop = AtomicBool::new(false);
        let mut summary = live::RoomHearingHealth::default();
        within_deadline(&stop, || {
            live::run_until_with_listener(session, room, &stop, |health| {
                summary = health.clone();
                if health.reconnects >= 1 {
                    stop.store(true, Ordering::Relaxed);
                }
            })
        })?;
        assert_eq!(seen.lock().unwrap().len(), 2, "{:?}", seen.lock().unwrap());
        assert_eq!(summary.utterances_observed, 2);
        assert_eq!(summary.wakes_emitted, 1, "the reply after our voice wakes");
        let inbox =
            crate::message::Message::with_storage(storage).list(&crate::message::ListOptions {
                reader: "table-listener",
                unread: true,
                limit: 10,
            })?;
        let text = format!("{:?}", inbox.entries);
        assert!(
            text.contains("follow-up") && text.contains("Sure, over here."),
            "{text}"
        );
        Ok(())
    }

    /// A stalled session cannot hold a newer one behind it: A stays open with
    /// nothing in it, B arrives with more records than its bounded channel
    /// holds, and room hearing takes B, hears all of it, and releases A.
    #[test]
    fn room_listener_organ_prefers_the_newest_session_over_a_stalled_one() -> Result<()> {
        let (_dir, storage, options) = organ_room("room-newest", 0.0)?;
        let (feed_tx, feed) = std::sync::mpsc::channel();
        let (stalled_tx, stalled) = std::sync::mpsc::sync_channel::<live::MicRecord>(128);
        feed_tx
            .send(live::MicSession {
                sender: "robot".into(),
                order: 1,
                records: stalled,
            })
            .unwrap();
        let (b_tx, b_records) = std::sync::mpsc::sync_channel(128);
        // A session accepted earlier than A, arriving late: dropped unheard.
        let (old_tx, old_records) = std::sync::mpsc::channel();
        old_tx
            .send(live::MicRecord::Capture(
                organ_records(0, 1, &[])[0].clone(),
            ))
            .unwrap();
        let feeder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            feed_tx
                .send(live::MicSession {
                    sender: "robot".into(),
                    order: 2,
                    records: b_records,
                })
                .unwrap();
            feed_tx
                .send(live::MicSession {
                    sender: "robot".into(),
                    order: 0,
                    records: old_records,
                })
                .unwrap();
            // 129 records through a channel of 128: only a reader keeps it moving.
            for record in organ_records(1000, 129, &[(10, 22)]) {
                b_tx.send(live::MicRecord::Capture(record)).unwrap();
            }
            drop(b_tx);
            feed_tx
        });
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let room = RoomListener::new(
            RoomHearConfig {
                poll_direction: false,
                ..RoomHearConfig::default()
            },
            Counting(seen.clone()),
        )?;
        let session = live::prepare_validated(storage, options)?.with_organ_feed(feed);
        let stop = AtomicBool::new(false);
        let mut summary = live::RoomHearingHealth::default();
        within_deadline(&stop, || {
            live::run_until_with_listener(session, room, &stop, |health| {
                summary = health.clone();
                if health.utterances_observed >= 1 && health.reconnects >= 2 {
                    stop.store(true, Ordering::Relaxed);
                }
            })
        })?;
        let _feed_tx = feeder.join().unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1, "B's one burst was heard");
        // A's receiver was dropped when B replaced it.
        assert!(stalled_tx
            .send(live::MicRecord::Capture(Vec::new()))
            .is_err());
        assert!(summary.reconnects >= 2);
        Ok(())
    }

    #[test]
    fn multi_speaker_blended_bearing_does_not_trigger_anonymous_followup() {
        let mut cfg = RoomAddressingConfig::default();
        cfg.wake_names = vec!["Ada".into()];
        let mk_bearing = |ang: f32| {
            Some(AudioBearing {
                angle_radians: ang,
                yaw_radians: FRAC_PI_2 - ang,
                front_back_ambiguous: true,
                samples: 3,
                read_unix_s: 0.0,
            })
        };
        let mk_utt = |utc_ms: u64,
                      text: &str,
                      speaker: RoomSpeakerLabel,
                      sub_turns: Vec<RoomSubTurn>,
                      ang: f32| RoomUtterance {
            utc_ms,
            start_s: 0.0,
            end_s: 3.0,
            dur_s: 3.0,
            forced_split: false,
            text: text.into(),
            speaker,
            sub_turns,
            bearing: mk_bearing(ang),
            input_rms: 0.05,
            normalized_rms: 0.06,
            pcm_16k: Vec::new(),
        };
        let g1 = RoomSpeakerLabel::Guest {
            guest_id: 1,
            score: 0.9,
            is_new_guest: false,
        };
        let g2 = RoomSpeakerLabel::Guest {
            guest_id: 2,
            score: 0.9,
            is_new_guest: false,
        };
        let g3 = RoomSpeakerLabel::Guest {
            guest_id: 3,
            score: 0.9,
            is_new_guest: false,
        };

        // Direction 1: single Guest 1 says "Ada" at 0.0 rad -> 1 s later mixed
        // Guest 2 -> Guest 3 speaks at blended 0.1 rad -> must NOT follow-up.
        let mut c1 = RoomTableCollector::new(cfg.clone()).unwrap();
        assert!(matches!(
            c1.observe(mk_utt(1_000, "Ada, look.", g1.clone(), Vec::new(), 0.0)),
            RoomTableAction::Wake(RoomWakeBatch {
                trigger: RoomWakeTrigger::DirectName { .. },
                ..
            })
        ));
        let mixed_23 = mk_utt(
            2_000,
            "pass the dice",
            g2.clone(),
            vec![
                RoomSubTurn {
                    start_s: 0.0,
                    end_s: 1.5,
                    speaker: g2.clone(),
                    frames: 18,
                },
                RoomSubTurn {
                    start_s: 1.5,
                    end_s: 3.0,
                    speaker: g3.clone(),
                    frames: 18,
                },
            ],
            0.1,
        );
        assert!(
            matches!(c1.observe(mixed_23), RoomTableAction::NoteOnly),
            "mixed segment with blended bearing must not trigger anonymous seat follow-up"
        );
        // Positive control 1: genuine same-label sub-turn (Guest 1 inside mixed segment) still follows up.
        let mixed_21 = mk_utt(
            2_500,
            "actually wait",
            g2.clone(),
            vec![
                RoomSubTurn {
                    start_s: 0.0,
                    end_s: 1.5,
                    speaker: g2.clone(),
                    frames: 18,
                },
                RoomSubTurn {
                    start_s: 1.5,
                    end_s: 3.0,
                    speaker: g1.clone(),
                    frames: 18,
                },
            ],
            1.5,
        );
        assert!(matches!(
            c1.observe(mixed_21),
            RoomTableAction::Wake(RoomWakeBatch {
                trigger: RoomWakeTrigger::FollowUp { .. },
                ..
            })
        ));

        // Direction 2 (reversed): mixed Guest 1 -> Guest 2 says "Ada" at blended 0.0 rad
        // -> 1 s later single Guest 3 speaks at 0.1 rad -> saved floor must NOT carry blended bearing.
        let mut c2 = RoomTableCollector::new(cfg.clone()).unwrap();
        let mixed_12 = mk_utt(
            1_000,
            "Ada, your turn",
            g1.clone(),
            vec![
                RoomSubTurn {
                    start_s: 0.0,
                    end_s: 1.5,
                    speaker: g1.clone(),
                    frames: 18,
                },
                RoomSubTurn {
                    start_s: 1.5,
                    end_s: 3.0,
                    speaker: g2.clone(),
                    frames: 18,
                },
            ],
            0.0,
        );
        assert!(matches!(
            c2.observe(mixed_12),
            RoomTableAction::Wake(RoomWakeBatch {
                trigger: RoomWakeTrigger::DirectName { .. },
                ..
            })
        ));
        assert!(
            matches!(
                c2.observe(mk_utt(2_000, "rolling now", g3.clone(), Vec::new(), 0.1)),
                RoomTableAction::NoteOnly
            ),
            "saved floor from mixed segment must not match another guest by blended angle"
        );

        // Positive control 2: two single-speaker segments within bearing tolerance still follow up.
        let mut c3 = RoomTableCollector::new(cfg).unwrap();
        assert!(matches!(
            c3.observe(mk_utt(1_000, "Ada, check this.", g1, Vec::new(), 0.0)),
            RoomTableAction::Wake(RoomWakeBatch {
                trigger: RoomWakeTrigger::DirectName { .. },
                ..
            })
        ));
        assert!(matches!(
            c3.observe(mk_utt(2_000, "right here.", g2, Vec::new(), 0.1)),
            RoomTableAction::Wake(RoomWakeBatch {
                trigger: RoomWakeTrigger::FollowUp { .. },
                ..
            })
        ));
    }

    #[test]
    fn unattributed_short_turn_wakes_on_name_and_requires_bearing_for_followup() {
        let mut cfg = RoomAddressingConfig::default();
        cfg.wake_names = vec!["Klara".to_owned()];
        cfg.follow_up_window_s = 10.0;
        let mut collector = RoomTableCollector::new(cfg).unwrap();

        let unknown = RoomSpeakerLabel::Unattributed {
            reason: "short utterance".to_owned(),
        };
        let u1 = make_test_utterance(1_000, unknown.clone(), "Klara?", None);
        assert!(matches!(
            collector.observe(u1),
            RoomTableAction::Wake(b) if matches!(b.trigger, RoomWakeTrigger::DirectName { .. })
        ));

        // Bearing-less Unattributed bystander must NOT hijack follow-up.
        let u2 = make_test_utterance(3_000, unknown.clone(), "Yeah.", None);
        assert_eq!(collector.observe(u2), RoomTableAction::NoteOnly);

        // Same chair bearing on an anonymous floor DOES follow up cleanly.
        let u3 = make_test_utterance(5_000, unknown.clone(), "Klara!", Some(0.7));
        assert!(matches!(collector.observe(u3), RoomTableAction::Wake(_)));

        let u4 = make_test_utterance(7_000, unknown, "Over here.", Some(0.7));
        assert!(matches!(
            collector.observe(u4),
            RoomTableAction::Wake(b) if matches!(b.trigger, RoomWakeTrigger::FollowUp { .. })
        ));
    }

    #[test]
    fn room_listener_propagates_forced_split_and_accepts_custom_segmenter() {
        struct SingleForcedSegmenter {
            emitted: bool,
        }
        impl RoomSegmenter for SingleForcedSegmenter {
            fn in_speech(&self) -> bool {
                !self.emitted
            }
            fn push_24k(
                &mut self,
                _samples_24k: &[f32],
                on_segment: &mut dyn FnMut(RoomVadSegment),
            ) -> Result<()> {
                if !self.emitted {
                    self.emitted = true;
                    on_segment(RoomVadSegment {
                        samples: vec![0.05; HEAR_RATE],
                        rate: HEAR_RATE,
                        start_s: 0.0,
                        end_s: 1.0,
                        forced_split: true,
                    });
                }
                Ok(())
            }
            fn flush(&mut self, _on_segment: &mut dyn FnMut(RoomVadSegment)) -> Result<()> {
                Ok(())
            }
        }

        let backend = CountingMockBackend {
            calls: 0,
            observed_rms: Vec::new(),
            received_bearings: Vec::new(),
        };
        let mut listener = RoomListener::with_segmenter(
            RoomHearConfig::default(),
            SingleForcedSegmenter { emitted: false },
            backend,
        )
        .expect("listener with custom segmenter");
        let utts = listener.push_frame(&[0.0; 1_920], None).expect("push");
        assert_eq!(utts.len(), 1);
        assert!(utts[0].forced_split);
        assert!(utts[0].format_line().ends_with("[cont]"));
    }

    #[cfg(feature = "discord-hearing")]
    mod voxtral_room_tests {
        use super::super::voxtral_room::*;
        use super::*;
        use crate::relations::{ProfileInput, Relations};
        use crate::storage::{initialize_signer, Storage};
        use crate::voice::{LoadedSpeakerBank, Voice, VOICEPRINT_FORMAT_VP03};
        use mary::hear::ProsodyFrames;
        use mary::models::voxtral::voiceprint::{
            fit_discriminative_voiceprint, AttributionConfig, DiarizerConfig, DEFAULT_LDA_CG_ITERS,
            DEFAULT_LDA_SHRINK_FRAC,
        };

        fn synth_speaker_frames(dim: usize, n_frames: usize, speaker_idx: usize) -> Vec<f32> {
            let mut out = Vec::with_capacity(n_frames * dim);
            for t in 0..n_frames {
                for d in 0..dim {
                    let bg = 2.0 + 0.1 * ((d % 5) as f32);
                    let spk = if d % 4 == speaker_idx % 4 { 1.4 } else { -0.35 };
                    let ripple = 0.04 * (((t * 13 + d * 7) % 11) as f32 - 5.0) / 5.0;
                    out.push(bg + spk + ripple);
                }
            }
            out
        }

        #[test]
        fn voxtral_room_diarizer_engine_known_first_guest_clustering_subturns_and_live_promotion() {
            let dir = tempfile::tempdir().expect("tempdir");
            let pile = dir.path().join("room.pile");
            let key = dir.path().join("room.key");
            std::fs::File::create(&pile).unwrap();
            initialize_signer(&pile, Some(&key)).unwrap();
            let storage = Storage::new(pile, Some(key));

            let rel = Relations::with_storage(storage.clone());
            let alpha = rel
                .add(
                    ProfileInput {
                        label: "Alpha".to_owned(),
                        ..Default::default()
                    },
                    None,
                    &[],
                )
                .expect("add Alpha")
                .person;
            let beta = rel
                .add(
                    ProfileInput {
                        label: "Beta".to_owned(),
                        ..Default::default()
                    },
                    None,
                    &[],
                )
                .expect("add Beta")
                .person;

            let dim = 16usize;
            let a_train = synth_speaker_frames(dim, 24, 0);
            let b_bg = synth_speaker_frames(dim, 24, 1);
            let c_bg = synth_speaker_frames(dim, 24, 2);
            let vp_alpha = fit_discriminative_voiceprint(
                &[(a_train.as_slice(), 24, None)],
                &[(b_bg.as_slice(), 24, None), (c_bg.as_slice(), 24, None)],
                dim,
                DEFAULT_LDA_SHRINK_FRAC,
                DEFAULT_LDA_CG_ITERS,
            )
            .expect("fit Alpha VP03");

            Voice::with_storage(storage.clone())
                .enroll_voiceprint(alpha, vp_alpha.to_le_bytes(), 0.25, VOICEPRINT_FORMAT_VP03)
                .expect("enroll Alpha");

            let mut dcfg = DiarizerConfig::default();
            dcfg.min_promote_frames = 20;
            dcfg.window_frames = 10;
            dcfg.hop_frames = 5;
            dcfg.min_turn_frames = 5;

            let mut engine =
                VoxtralRoomDiarizerEngine::new(storage.clone(), dcfg, AttributionConfig::default())
                    .with_min_subturn_frames(20);

            // 1. Enrolled Alpha -> Known(Alpha)
            let pf_a = ProsodyFrames {
                frames: synth_speaker_frames(dim, 12, 0),
                count: 12,
                dim,
            };
            let rms12 = vec![0.08f32; 12];
            let (spk_a, _) = engine.attribute_and_diarize(&pf_a, &rms12).unwrap();
            assert!(
                matches!(spk_a, RoomSpeakerLabel::Known { person, ref label, .. } if person == alpha && label == "Alpha"),
                "expected Known(Alpha), got {spk_a:?}"
            );

            // 2. Unenrolled Beta (2 utterances of 12 frames = 24 active frames) -> consistent Guest(1)
            let pf_b1 = ProsodyFrames {
                frames: synth_speaker_frames(dim, 12, 1),
                count: 12,
                dim,
            };
            let (spk_b1, _) = engine.attribute_and_diarize(&pf_b1, &rms12).unwrap();
            assert!(
                matches!(
                    spk_b1,
                    RoomSpeakerLabel::Guest {
                        guest_id: 1,
                        is_new_guest: true,
                        ..
                    }
                ),
                "expected new Guest 1, got {spk_b1:?}"
            );
            let (spk_b2, _) = engine.attribute_and_diarize(&pf_b1, &rms12).unwrap();
            assert!(
                matches!(
                    spk_b2,
                    RoomSpeakerLabel::Guest {
                        guest_id: 1,
                        is_new_guest: false,
                        ..
                    }
                ),
                "expected repeat Guest 1, got {spk_b2:?}"
            );

            // 3. Unenrolled Gamma -> distinct Guest(2)
            let pf_c = ProsodyFrames {
                frames: synth_speaker_frames(dim, 12, 2),
                count: 12,
                dim,
            };
            let (spk_c, _) = engine.attribute_and_diarize(&pf_c, &rms12).unwrap();
            assert!(
                matches!(
                    spk_c,
                    RoomSpeakerLabel::Guest {
                        guest_id: 2,
                        is_new_guest: true,
                        ..
                    }
                ),
                "expected new Guest 2, got {spk_c:?}"
            );

            // 4. Back-to-back 30-frame continuous segment: Alpha (15) then Beta (15) -> 2 sub-turns!
            let mut combined = synth_speaker_frames(dim, 15, 0);
            combined.extend_from_slice(&synth_speaker_frames(dim, 15, 1));
            let pf_combo = ProsodyFrames {
                frames: combined,
                count: 30,
                dim,
            };
            let rms30 = vec![0.08f32; 30];
            let (_primary, sub_turns) = engine.attribute_and_diarize(&pf_combo, &rms30).unwrap();
            assert_eq!(
                sub_turns.len(),
                2,
                "expected 2 sub-turns on back-to-back Alpha -> Beta, got {sub_turns:?}"
            );
            assert!(
                matches!(sub_turns[0].speaker, RoomSpeakerLabel::Known { person, .. } if person == alpha),
                "first sub-turn must be Alpha: {:?}",
                sub_turns[0]
            );
            assert!(
                matches!(
                    sub_turns[1].speaker,
                    RoomSpeakerLabel::Guest { guest_id: 1, .. }
                ),
                "second sub-turn must be Guest 1: {:?}",
                sub_turns[1]
            );

            // 5. Promote Guest 1 -> Beta via OOF-calibrated VP03 -> retires Guest 1 -> next utterance is Known(Beta)!
            let stats = engine.guest_stats();
            assert!(stats.iter().any(|s| s.guest_id == 1 && s.promotable));
            let (enrolled_id, cal) = engine
                .promote_guest_to_person_calibrated(
                    1,
                    beta,
                    &[(a_train.as_slice(), 24, None)],
                    0.10,
                )
                .expect("promote Guest 1 to Beta with OOF calibration");
            assert_ne!(enrolled_id, beta);
            assert!(cal.min_score.is_finite());
            assert!(
                !engine.guest_stats().iter().any(|s| s.guest_id == 1),
                "Guest 1 must be retired after promotion"
            );

            let (spk_b_after, _) = engine.attribute_and_diarize(&pf_b1, &rms12).unwrap();
            assert!(
                matches!(spk_b_after, RoomSpeakerLabel::Known { person, ref label, .. } if person == beta && label == "Beta"),
                "expected live hot-reloaded Known(Beta) immediately after calibrated promotion, got {spk_b_after:?}"
            );

            // 6. Verify bearing forwarding tracks guest seat angles on Guest 2.
            let left_seat = AudioBearing {
                angle_radians: 0.45,
                yaw_radians: FRAC_PI_2 - 0.45,
                front_back_ambiguous: true,
                samples: 3,
                read_unix_s: 1234.0,
            };
            let (spk_c_bearing, _) = engine
                .attribute_and_diarize_with_bearing(&pf_c, &rms12, Some(left_seat))
                .unwrap();
            assert!(
                matches!(spk_c_bearing, RoomSpeakerLabel::Guest { guest_id: 2, .. }),
                "expected Guest 2 with bearing, got {spk_c_bearing:?}"
            );
            let g2 = engine
                .guest_stats()
                .into_iter()
                .find(|g| g.guest_id == 2)
                .expect("Guest 2 stats");
            assert_eq!(g2.bearing_count, 1);
            assert!((g2.mean_bearing_rad.unwrap() - 0.45).abs() < 1e-3);
        }

        #[test]
        fn voxtral_room_diarizer_engine_handles_open_world_concurrent_voiceprints() {
            let dir = tempfile::tempdir().expect("tempdir");
            let pile = dir.path().join("room-conflict.pile");
            let key = dir.path().join("room-conflict.key");
            std::fs::File::create(&pile).unwrap();
            initialize_signer(&pile, Some(&key)).unwrap();
            let storage = Storage::new(pile, Some(key));

            let rel = Relations::with_storage(storage.clone());
            let alpha = rel
                .add(
                    ProfileInput {
                        label: "Alpha".to_owned(),
                        ..Default::default()
                    },
                    None,
                    &[],
                )
                .expect("add Alpha")
                .person;

            let dim = 16usize;
            let a1 = synth_speaker_frames(dim, 20, 0);
            let b1 = synth_speaker_frames(dim, 20, 1);
            let c1 = synth_speaker_frames(dim, 20, 2);
            let d1 = synth_speaker_frames(dim, 20, 3);
            let vp1 = fit_discriminative_voiceprint(
                &[(a1.as_slice(), 20, None)],
                &[(b1.as_slice(), 20, None), (c1.as_slice(), 20, None)],
                dim,
                DEFAULT_LDA_SHRINK_FRAC,
                DEFAULT_LDA_CG_ITERS,
            )
            .unwrap();
            let vp2 = fit_discriminative_voiceprint(
                &[(a1.as_slice(), 20, None)],
                &[(b1.as_slice(), 20, None), (d1.as_slice(), 20, None)],
                dim,
                DEFAULT_LDA_SHRINK_FRAC,
                DEFAULT_LDA_CG_ITERS,
            )
            .unwrap();

            // Simulate two concurrent maximal heads for Alpha from a distributed merge.
            let bank = LoadedSpeakerBank::from_enrolled(vec![
                (alpha, "Alpha".to_owned(), vp1, 0.25),
                (alpha, "Alpha".to_owned(), vp2, 0.25),
            ])
            .unwrap();
            assert!(
                bank.settled_bank().is_none(),
                "concurrent heads must exercise the open-world conflict path"
            );
            assert!(
                bank.reference_bg_mean().is_some(),
                "reference_bg_mean must work even with concurrent heads"
            );

            let mut dcfg = DiarizerConfig::default();
            dcfg.window_frames = 10;
            dcfg.hop_frames = 5;
            dcfg.min_turn_frames = 5;
            let mut engine =
                VoxtralRoomDiarizerEngine::new(storage, dcfg, AttributionConfig::default())
                    .with_min_subturn_frames(20);

            let pf_a = ProsodyFrames {
                frames: synth_speaker_frames(dim, 12, 0),
                count: 12,
                dim,
            };
            let pf_b = ProsodyFrames {
                frames: synth_speaker_frames(dim, 12, 1),
                count: 12,
                dim,
            };
            let rms12 = vec![0.08f32; 12];
            let (spk_a, _) = engine
                .attribute_and_diarize_with_bank(&pf_a, &rms12, Some(&bank))
                .unwrap();
            assert!(
                matches!(spk_a, RoomSpeakerLabel::Known { person, .. } if person == alpha),
                "open-world concurrent Alpha heads must still identify Alpha, got {spk_a:?}"
            );
            let (spk_b, _) = engine
                .attribute_and_diarize_with_bank(&pf_b, &rms12, Some(&bank))
                .unwrap();
            assert!(
                matches!(spk_b, RoomSpeakerLabel::Guest { guest_id: 1, .. }),
                "unenrolled Beta must cluster as Guest 1, got {spk_b:?}"
            );

            // Also verify sliding sub-turn splitting under the open-world conflict path!
            let mut combo = synth_speaker_frames(dim, 15, 0);
            combo.extend_from_slice(&synth_speaker_frames(dim, 15, 1));
            let pf_combo = ProsodyFrames {
                frames: combo,
                count: 30,
                dim,
            };
            let rms30 = vec![0.08f32; 30];
            let (_dom, turns) = engine
                .attribute_and_diarize_with_bank(&pf_combo, &rms30, Some(&bank))
                .unwrap();
            assert_eq!(
                turns.len(),
                2,
                "expected 2 sub-turns under concurrent heads, got {turns:?}"
            );
            assert!(
                matches!(turns[0].speaker, RoomSpeakerLabel::Known { person, .. } if person == alpha)
            );
            assert!(matches!(
                turns[1].speaker,
                RoomSpeakerLabel::Guest { guest_id: 1, .. }
            ));
        }

        #[test]
        fn room_overlap_gate_flags_l16_overlap_and_fails_soft_on_empty_or_wrong_dim() {
            struct ThresholdFirstFeatureGate(f32);
            impl RoomOverlapGate for ThresholdFirstFeatureGate {
                fn check_l16(&self, frames: &[f32], n_frames: usize) -> Result<(bool, f32)> {
                    let dim = mary::models::voxtral::overlap::OVERLAP_DIM;
                    anyhow::ensure!(frames.len() == n_frames * dim);
                    let score = frames[0] * 2.0;
                    Ok((score >= self.0, score))
                }
            }

            let gate =
                ThresholdFirstFeatureGate(mary::models::voxtral::overlap::STRICT_ARRAY_CUTOFF);
            let dim = mary::models::voxtral::overlap::OVERLAP_DIM;

            let mut solo = vec![0.0f32; 4 * dim];
            solo[0] = 0.5;
            let solo_pf = ProsodyFrames {
                frames: solo,
                count: 4,
                dim,
            };
            assert!(evaluate_overlap_gate(&gate, &solo_pf).unwrap().is_none());

            let mut ovl = vec![0.0f32; 4 * dim];
            ovl[0] = 2.5;
            let ovl_pf = ProsodyFrames {
                frames: ovl,
                count: 4,
                dim,
            };
            let score = evaluate_overlap_gate(&gate, &ovl_pf)
                .unwrap()
                .expect("overlap must fire");
            assert!((score - 5.0).abs() < 1e-6);

            let wrong_dim_pf = ProsodyFrames {
                frames: vec![1.0; 16],
                count: 4,
                dim: 4,
            };
            assert!(evaluate_overlap_gate(&gate, &wrong_dim_pf)
                .unwrap()
                .is_none());
            let empty_pf = ProsodyFrames {
                frames: Vec::new(),
                count: 0,
                dim,
            };
            assert!(evaluate_overlap_gate(&gate, &empty_pf).unwrap().is_none());
        }
    }
}

#[cfg(all(test, feature = "discord-hearing"))]
mod campplus_tests {
    use super::*;
    use crate::storage::{initialize_signer, Storage};
    use crate::voice::{Voice, VOICEPRINT_FORMAT_CP01};
    use mary::models::campplus::diarize::Embedding;

    fn clip(x: f32) -> Embedding {
        let mut v = [0.; 192];
        v[0] = x;
        v[1] = (1. - x * x).sqrt();
        Embedding::new(&v).unwrap()
    }

    fn bytes(clip: &Embedding) -> Vec<u8> {
        clip.as_array()
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect()
    }

    fn scratch(dir: &tempfile::TempDir) -> Result<Storage> {
        let pile = dir.path().join("room.pile");
        let key = dir.path().join("room.key");
        std::fs::File::create(&pile)?;
        initialize_signer(&pile, Some(&key))?;
        Ok(Storage::new(pile, Some(key)))
    }

    #[test]
    fn match_existing_identifies_guest_without_minting_new_cluster() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = scratch(&dir)?;
        let mut room = CampPlusRoomDiarizerEngine::new(storage);
        let a = clip(1.0);
        let b = clip(-1.0);

        assert!(room.match_existing(&a, None)?.is_none());
        assert!(matches!(
            room.assign(&a, None)?,
            RoomSpeakerLabel::Guest {
                guest_id: 1,
                is_new_guest: true,
                ..
            }
        ));
        assert!(matches!(
            room.match_existing(&a, None)?,
            Some(RoomSpeakerLabel::Guest {
                guest_id: 1,
                is_new_guest: false,
                ..
            })
        ));
        // Distant clip must return None and leave next guest ID untouched.
        assert!(room.match_existing(&b, None)?.is_none());
        assert!(matches!(
            room.assign(&b, None)?,
            RoomSpeakerLabel::Guest {
                guest_id: 2,
                is_new_guest: true,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn seat_bonus_and_promotion_survive_bank_reload() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = scratch(&dir)?;
        let voice = Voice::with_storage(storage.clone());
        let person = crate::relations::Relations::with_storage(storage.clone())
            .add(
                crate::relations::ProfileInput {
                    label: "Ada".into(),
                    ..Default::default()
                },
                None,
                &[],
            )?
            .person;
        let mut room = CampPlusRoomDiarizerEngine::new(storage.clone());
        let seat = Some(AudioBearing {
            angle_radians: 0.9,
            yaw_radians: FRAC_PI_2 - 0.9,
            front_back_ambiguous: true,
            samples: 1,
            read_unix_s: 0.0,
        });
        let a = clip(1.);
        let b = clip(0.55);
        let mut control = CampPlusRoomDiarizerEngine::new(storage);
        control.assign(&a, None)?;
        assert!(matches!(
            control.assign(&b, None)?,
            RoomSpeakerLabel::Guest { guest_id: 2, .. }
        ));
        assert!(matches!(
            room.assign(&a, seat)?,
            RoomSpeakerLabel::Guest {
                guest_id: 1,
                is_new_guest: true,
                ..
            }
        ));
        assert!(matches!(
            room.assign(&b, seat)?,
            RoomSpeakerLabel::Guest {
                guest_id: 1,
                is_new_guest: false,
                ..
            }
        ));
        assert!(room.promote_guest_to_person(1, person, 1.1).is_err());
        let id = room.promote_guest_to_person(1, person, 0.8)?;
        assert!(room.promote_guest_to_person(1, person, 0.8).is_err());
        let rows = voice.voiceprints()?.value;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].format, "cp01");
        assert_eq!(rows[0].data, bytes(&Embedding::prototype(&[a.clone(), b])?));
        assert!(
            matches!(room.assign(&a, None)?, RoomSpeakerLabel::Known { person: p, label, .. } if p == person && label == "Ada")
        );
        voice.retire_voiceprint(person)?;
        assert!(matches!(
            room.assign(&a, seat)?,
            RoomSpeakerLabel::Guest {
                guest_id: 2,
                is_new_guest: true,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn concurrent_cp01_heads_compete_only_across_people() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = scratch(&dir)?;
        let voice = Voice::with_storage(storage.clone());
        let p = Id::new([1; 16]).unwrap();
        let q = Id::new([2; 16]).unwrap();
        let mut room = CampPlusRoomDiarizerEngine::new(storage.clone());
        voice.enroll_voiceprint(p, bytes(&clip(0.8)), 0.7, VOICEPRINT_FORMAT_CP01)?;
        voice.enroll_voiceprint(q, bytes(&clip(0.7)), 0.6, VOICEPRINT_FORMAT_CP01)?;
        // No supersedes edges: both concurrent heads are indexed durably
        // into the stored Rank9 view so they compete only across people.
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = storage.open_collection_read_as(
                writer.store(),
                crate::schemas::voice::COLLECTION_SCOPE_ID,
                &node,
                runtime,
            )?;
            for (x, threshold) in [(0.8, 0.75), (0.95, 0.99)] {
                writer.commit(
                    source,
                    crate::voice::voiceprint_fragment(
                        p,
                        bytes(&clip(x)),
                        threshold,
                        VOICEPRINT_FORMAT_CP01,
                        &[],
                        crate::clock::point_now()?,
                    )?,
                )?;
            }
            writer.prepare_fact_indexes(
                source,
                triblespace::core::budget::Budget::SourceBytes(16 * 1024 * 1024),
            )?;
            triblespace::core::repo::StorageFlush::flush(writer.store())?;
            Ok(())
        })?;
        let bank = voice.load_campplus_bank()?;
        assert!(bank.notes.is_empty(), "{:?}", bank.notes);
        assert_eq!(bank.value.len(), 2);
        let (person, score, margin) = bank.value.identify(&clip(1.)).unwrap();
        assert_eq!(person, p);
        assert!((score - 0.8).abs() < 1e-5 && (margin.unwrap() - 0.1).abs() < 1e-5);
        assert!(
            matches!(room.assign(&clip(0.95), None)?, RoomSpeakerLabel::Known { person, score, .. } if person == p && score > 0.999)
        );
        Ok(())
    }

    #[test]
    fn assign_split_turns_emits_aba_sub_turns_and_isolates_bearing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = scratch(&dir)?;
        let mut room = CampPlusRoomDiarizerEngine::new(storage);
        let a = clip(1.0);
        // Orthogonal-ish speaker at cosine 0.55: would get pulled into Guest 1 if
        // the segment's blended chair bearing (+0.12 bonus) were forwarded!
        let b = clip(0.55);
        let seat = Some(AudioBearing {
            angle_radians: 0.9,
            yaw_radians: FRAC_PI_2 - 0.9,
            front_back_ambiguous: true,
            samples: 3,
            read_unix_s: 0.0,
        });

        // First establish Guest 1 at `seat` via a single-turn utterance.
        let single = [mary::models::campplus::diarize::SplitTurn {
            start_sample: 0,
            end_sample: 32_000,
            embedding: a.clone(),
        }];
        let (spk1, subs1) = room.assign_split_turns(&single, seat, 0.0)?;
        assert!(subs1.is_empty());
        assert!(matches!(
            spk1,
            RoomSpeakerLabel::Guest {
                guest_id: 1,
                is_new_guest: true,
                ..
            }
        ));

        // Now an A -> B -> A multi-turn split arrives with `seat`:
        // bearing must be withheld across split sub-turns so B becomes Guest 2,
        // while A1 and A2 both stay Guest 1 and Guest 1 is the dominant speaker.
        let aba = [
            mary::models::campplus::diarize::SplitTurn {
                start_sample: 0,
                end_sample: 48_000,
                embedding: a.clone(),
            },
            mary::models::campplus::diarize::SplitTurn {
                start_sample: 48_000,
                end_sample: 72_000,
                embedding: b,
            },
            mary::models::campplus::diarize::SplitTurn {
                start_sample: 72_000,
                end_sample: 120_000,
                embedding: a,
            },
        ];
        let (primary, subs) = room.assign_split_turns(&aba, seat, 0.0)?;
        assert_eq!(subs.len(), 3);
        assert!(matches!(
            primary,
            RoomSpeakerLabel::Guest { guest_id: 1, .. }
        ));
        assert!(matches!(
            subs[0].speaker,
            RoomSpeakerLabel::Guest { guest_id: 1, .. }
        ));
        assert!(matches!(
            subs[1].speaker,
            RoomSpeakerLabel::Guest {
                guest_id: 2,
                is_new_guest: true,
                ..
            }
        ));
        assert!(matches!(
            subs[2].speaker,
            RoomSpeakerLabel::Guest { guest_id: 1, .. }
        ));
        assert!((subs[1].start_s - 3.0).abs() < 1e-6 && (subs[1].end_s - 4.5).abs() < 1e-6);

        let utt = RoomUtterance {
            utc_ms: 0,
            start_s: 0.0,
            end_s: 7.5,
            dur_s: 7.5,
            forced_split: false,
            text: "First part, ja, second part.".into(),
            speaker: primary,
            sub_turns: subs,
            bearing: None,
            input_rms: 0.05,
            normalized_rms: 0.06,
            pcm_16k: Vec::new(),
        };
        assert_eq!(
            utt.format_line(),
            "[Guest 1 -> Guest 2 -> Guest 1] First part, ja, second part."
        );
        Ok(())
    }

    #[test]
    fn turn_splitting_config_validates_on_backend() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = scratch(&dir)?;
        let backend = CampPlusRoomBackend::<mary::hear::Ears, ()>::new(
            None,
            (),
            CampPlusRoomDiarizerEngine::new(storage),
        );
        let mut bad = mary::models::campplus::diarize::TurnSplitConfig::default();
        bad.collar_s = 0.5;
        assert!(backend.with_turn_splitting(Some(bad)).is_err());

        let dir2 = tempfile::tempdir()?;
        let storage2 = scratch(&dir2)?;
        let backend2 = CampPlusRoomBackend::<mary::hear::Ears, ()>::new(
            None,
            (),
            CampPlusRoomDiarizerEngine::new(storage2),
        );
        assert!(backend2.with_turn_splitting(None).is_ok());
        Ok(())
    }

    #[test]
    fn assign_split_turns_coalesces_adjacent_same_speaker_and_unattributed_runs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = scratch(&dir)?;
        let mut room = CampPlusRoomDiarizerEngine::new(storage.clone());
        // Seed Guest 1 with clip(0.85) so two sub-turns at clip(1.0) and clip(0.55)
        // both match Guest 1's centroid (cos >= 0.63 with 0.85) even though their
        // pairwise cosine (0.55) is below 0.63.
        let seed = clip(0.85);
        room.assign(&seed, None)?;

        let pair = [
            mary::models::campplus::diarize::SplitTurn {
                start_sample: 0,
                end_sample: 32_000,
                embedding: clip(1.0),
            },
            mary::models::campplus::diarize::SplitTurn {
                start_sample: 32_000,
                end_sample: 64_000,
                embedding: clip(0.55),
            },
        ];
        let (primary, subs) = room.assign_split_turns(&pair, None, 0.0)?;
        assert!(matches!(
            primary,
            RoomSpeakerLabel::Guest { guest_id: 1, .. }
        ));
        assert!(
            subs.is_empty(),
            "two adjacent turns resolving to Guest 1 should coalesce to single-speaker, got {subs:?}"
        );

        let person = crate::relations::Relations::with_storage(storage.clone())
            .add(
                crate::relations::ProfileInput {
                    label: "Ada".into(),
                    ..Default::default()
                },
                None,
                &[],
            )?
            .person;
        room.promote_guest_to_person(1, person, 0.63)?;
        let (known, known_subs) = room.assign_split_turns(&pair, None, 0.0)?;
        assert!(matches!(known, RoomSpeakerLabel::Known { person: p, .. } if p == person));
        assert!(known_subs.is_empty(), "known speaker turns should coalesce");

        // Two short sub-turns (< min_enroll_s) that both fall back to Unattributed
        // remain distinct: anonymity is not evidence of speaker identity.
        let short_pair = [
            mary::models::campplus::diarize::SplitTurn {
                start_sample: 0,
                end_sample: 16_000,
                embedding: clip(-1.0),
            },
            mary::models::campplus::diarize::SplitTurn {
                start_sample: 16_000,
                end_sample: 32_000,
                embedding: clip(-0.9),
            },
        ];
        let (u_primary, u_subs) = room.assign_split_turns(&short_pair, None, 2.0)?;
        assert!(matches!(u_primary, RoomSpeakerLabel::Unattributed { .. }));
        assert_eq!(
            u_subs.len(),
            2,
            "anonymous turns must retain their acoustic boundary"
        );
        let mut cfg = RoomAddressingConfig::default();
        cfg.wake_names = vec!["Ada".into()];
        let mut collector = RoomTableCollector::new(cfg)?;
        let bearing = AudioBearing {
            angle_radians: 0.6,
            yaw_radians: 0.0,
            front_back_ambiguous: true,
            samples: 2,
            read_unix_s: 1.0,
        };
        let utterance = |utc_ms, text: &str, sub_turns| RoomUtterance {
            utc_ms,
            start_s: 0.0,
            end_s: 2.0,
            dur_s: 2.0,
            forced_split: false,
            text: text.into(),
            speaker: u_primary.clone(),
            sub_turns,
            bearing: Some(bearing),
            input_rms: 0.1,
            normalized_rms: 0.1,
            pcm_16k: vec![],
        };
        assert!(matches!(
            collector.observe(utterance(0, "Ada", vec![])),
            RoomTableAction::Wake(_)
        ));
        assert_eq!(
            collector.observe(utterance(1000, "yes", u_subs)),
            RoomTableAction::NoteOnly
        );
        Ok(())
    }
}
