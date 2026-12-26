//! The existing rate-local VAD; no transport, device, model, or file input.

#[derive(Clone, Debug)]
pub(crate) struct VadConfig {
    frame_ms: usize,
    start_frames: usize,
    hangover_ms: usize,
    min_utt_ms: usize,
    max_utt_s: f32,
    ratio: f32,
    abs_floor: f32,
    preroll_ms: usize,
}

impl Default for VadConfig {
    fn default() -> Self {
        VadConfig {
            frame_ms: 20,
            start_frames: 3,
            hangover_ms: 700,
            min_utt_ms: 300,
            // Stay inside the feature extractor's 30 s window.
            max_utt_s: 28.0,
            ratio: 3.5,
            abs_floor: 0.008,
            preroll_ms: 240,
        }
    }
}

/// Target active-speech RMS (`-24 dBFS`) for far-field room level control
/// (`Goal 40c2901d`, Knowledge `68f4dee4`).
#[allow(dead_code)]
pub(crate) const ROOM_TARGET_RMS: f32 = 0.063;
/// Maximum linear boost (`+24 dB` = `15.85x`) applied by [`normalize_room_segment_rms`]
/// so digital silence or quiet room hum is never amplified into speech-level noise.
#[allow(dead_code)]
pub(crate) const ROOM_MAX_GAIN_DB: f32 = 24.0;

impl VadConfig {
    /// Override only the silence needed to end a turn; retain all other VAD
    /// and final-tail rules. Transport-specific callers can choose a pause
    /// policy without changing the shared capture/file default.
    pub(crate) fn with_end_silence_ms(mut self, milliseconds: usize) -> Self {
        self.hangover_ms = milliseconds;
        self
    }

    /// Far-field room microphone profile (`Goal 40c2901d`, Knowledge `68f4dee4`):
    /// lowers `abs_floor` from `0.008` (`-42 dBFS`) to `0.0018` (`-55 dBFS`) and
    /// `ratio` from `3.5` (`+10.9 dB`) to `2.8` (`+8.9 dB`) so distant table
    /// talkers sitting at `-45..-51 dBFS` open the segmenter cleanly while
    /// preserving `VadConfig::default()` unchanged for close-mic streams.
    #[allow(dead_code)]
    pub(crate) fn room_far_field() -> Self {
        Self {
            ratio: 2.8,
            abs_floor: 0.0018,
            ..Self::default()
        }
    }
}

/// Soft-limited per-segment level control for far-field room speech
/// (`Goal 40c2901d`, Knowledge `68f4dee4`).
///
/// Estimates active RMS over samples above `0.25 * whole_rms`, boosts quiet
/// far-field segments toward `target_rms` (clamped at `<= max_gain_db`), and
/// applies a smooth `0.95 * tanh(x / 0.95)` ceiling only when peaks exceed
/// `0.95` so close talkers never hard-clip and near-silence stays quiet.
#[allow(dead_code)]
pub(crate) fn normalize_room_segment_rms(
    samples: &[f32],
    target_rms: f32,
    max_gain_db: f32,
) -> Vec<f32> {
    if samples.is_empty()
        || !target_rms.is_finite()
        || target_rms <= 0.0
        || !max_gain_db.is_finite()
        || max_gain_db < 0.0
    {
        return samples.to_vec();
    }
    let mut sq = 0.0f64;
    let mut finite_n = 0usize;
    for &s in samples {
        if s.is_finite() {
            sq += f64::from(s) * f64::from(s);
            finite_n += 1;
        }
    }
    if finite_n == 0 {
        return vec![0.0; samples.len()];
    }
    let whole_rms = (sq / (finite_n as f64)).sqrt() as f32;
    if whole_rms < 1e-5 {
        return samples.iter().map(|&s| if s.is_finite() { s } else { 0.0 }).collect();
    }
    let gate = 0.25 * whole_rms;
    let mut act_sq = 0.0f64;
    let mut act_n = 0usize;
    for &s in samples {
        if s.is_finite() && s.abs() >= gate {
            act_sq += f64::from(s) * f64::from(s);
            act_n += 1;
        }
    }
    let active_rms = if act_n > 0 {
        (act_sq / (act_n as f64)).sqrt() as f32
    } else {
        whole_rms
    };
    let max_gain = 10.0f32.powf(max_gain_db / 20.0);
    let gain = (target_rms / active_rms.max(1e-6)).clamp(1.0 / max_gain, max_gain);

    let peak_after = samples
        .iter()
        .filter(|s| s.is_finite())
        .map(|&s| (s * gain).abs())
        .fold(0.0f32, f32::max);
    let soft_limit = peak_after > 0.95;

    samples
        .iter()
        .map(|&s| {
            let x = if s.is_finite() { s * gain } else { 0.0 };
            if soft_limit {
                0.95 * (x / 0.95).tanh()
            } else {
                x
            }
        })
        .collect()
}

/// A finished utterance at the segmenter's native rate.
pub(crate) struct Segment {
    pub(crate) samples: Vec<f32>,
    /// Sample rate of `samples` — the rate the segmenter ran at, which is the
    /// capture rate live and 16 kHz for recorded clips.
    pub(crate) rate: usize,
    pub(crate) start_s: f64,
    pub(crate) end_s: f64,
    /// True only when the hard `max_utt_s` cap forced the split instead of silence.
    pub(crate) forced_split: bool,
}

impl Segment {
    pub(crate) fn dur_s(&self) -> f64 {
        self.end_s - self.start_s
    }
}

/// Streaming energy-VAD segmenter. Feed arbitrary-size mono chunks at a fixed
/// rate; complete utterances go to `emit`. The SAME code path serves the live
/// capture and recorded files, which is what makes `hear once` a real gate.
pub(crate) struct Segmenter {
    cfg: VadConfig,
    rate: usize,
    frame: usize,
    pending: Vec<f32>,
    preroll: std::collections::VecDeque<f32>,
    preroll_cap: usize,
    noise_floor: f32,
    floor_warm: usize,
    in_speech: bool,
    speech_run: usize,
    silence_run: usize,
    current: Vec<f32>,
    utt_start_sample: u64,
    samples_seen: u64,
}

impl Segmenter {
    pub(crate) fn new(rate: usize, cfg: VadConfig) -> Self {
        let frame = rate * cfg.frame_ms / 1000;
        let preroll_cap = rate * cfg.preroll_ms / 1000;
        Segmenter {
            cfg,
            rate,
            frame,
            pending: Vec::new(),
            preroll: std::collections::VecDeque::with_capacity(preroll_cap),
            preroll_cap,
            noise_floor: 0.0,
            floor_warm: 0,
            in_speech: false,
            speech_run: 0,
            silence_run: 0,
            current: Vec::new(),
            utt_start_sample: 0,
            samples_seen: 0,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[f32], emit: &mut impl FnMut(Segment)) {
        self.pending.extend_from_slice(chunk);
        while self.pending.len() >= self.frame {
            let frame: Vec<f32> = self.pending.drain(..self.frame).collect();
            self.frame_in(&frame, emit);
        }
    }

    /// Everything captured of the current utterance so far, once it is
    /// admitted: once the part no future silence trim can remove reaches the
    /// minimum utterance (the same onset/preroll and minimum as `close`), so
    /// an utterance whose capture is handed out always completes as a
    /// Segment. The capture only grows until it closes, and the Segment is a
    /// prefix of it: a close after silence trims all but a ~200 ms tail of
    /// the trailing silence handed out here, so a caller that consumes the
    /// newly appended suffix hears that trailing silence as it happens,
    /// which a streaming recognizer needs before it can say how the last
    /// sentence ended. The Segment remains the authority for its final
    /// samples (including explicit-flush tails).
    pub(crate) fn captured(&self) -> Option<(u64, &[f32])> {
        if !self.in_speech {
            return None;
        }
        let discardable = (self.silence_run * self.frame).saturating_sub(self.rate * 200 / 1000);
        let kept = self.current.len().saturating_sub(discardable);
        (kept >= self.rate * self.cfg.min_utt_ms / 1000)
            .then_some((self.utt_start_sample, &self.current[..]))
    }

    /// Close the open utterance if it has gone `silence_ms` without speech,
    /// trimming its trailing silence exactly as the hangover close does. A
    /// caller that knows more than the energy (a finished sentence) ends an
    /// utterance sooner this way; whether it did is returned.
    pub(crate) fn end_if_silent(
        &mut self,
        silence_ms: usize,
        emit: &mut impl FnMut(Segment),
    ) -> bool {
        if !self.in_speech || self.silence_run * self.cfg.frame_ms < silence_ms {
            return false;
        }
        self.close_after_silence(emit);
        true
    }

    /// End of stream/file: close any open utterance.
    pub(crate) fn flush(&mut self, emit: &mut impl FnMut(Segment)) {
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            if self.in_speech {
                self.current.extend_from_slice(&rest);
                self.samples_seen += rest.len() as u64;
            }
        }
        if self.in_speech {
            self.close(emit);
        }
    }

    /// Half-duplex pause: the mouth is speaking, so `n` incoming samples are
    /// DROPPED — not un-captured. Any open utterance is abandoned (it would be
    /// self-echo), the speech state clears, the adaptive noise floor is KEPT
    /// (no re-warm-up on every reply), and the stream clock still advances so
    /// later timestamps stay stream-relative.
    pub(crate) fn pause_skip(&mut self, n: u64) {
        self.pending.clear();
        self.preroll.clear();
        self.current.clear();
        self.in_speech = false;
        self.speech_run = 0;
        self.silence_run = 0;
        self.samples_seen += n;
    }

    fn frame_in(&mut self, frame: &[f32], emit: &mut impl FnMut(Segment)) {
        let rms = (frame.iter().map(|&x| x * x).sum::<f32>() / frame.len() as f32).sqrt();

        let warm_frames = 500 / self.cfg.frame_ms;
        if self.floor_warm < warm_frames {
            self.noise_floor = if self.floor_warm == 0 {
                rms
            } else {
                0.7 * self.noise_floor + 0.3 * rms
            };
            self.floor_warm += 1;
        } else if !self.in_speech && rms < self.noise_floor * 2.0 {
            self.noise_floor = 0.98 * self.noise_floor + 0.02 * rms;
        }

        let threshold = (self.noise_floor * self.cfg.ratio).max(self.cfg.abs_floor);
        let speech = rms > threshold;

        if !self.in_speech {
            for &s in frame {
                if self.preroll.len() == self.preroll_cap {
                    self.preroll.pop_front();
                }
                self.preroll.push_back(s);
            }
            if speech {
                self.speech_run += 1;
                if self.speech_run >= self.cfg.start_frames {
                    self.in_speech = true;
                    self.silence_run = 0;
                    self.current = self.preroll.iter().copied().collect();
                    self.utt_start_sample = (self.samples_seen + frame.len() as u64)
                        .saturating_sub(self.current.len() as u64);
                }
            } else {
                self.speech_run = 0;
            }
        } else {
            self.current.extend_from_slice(frame);
            if speech {
                self.silence_run = 0;
            } else {
                self.silence_run += 1;
                let hangover_frames = self.cfg.hangover_ms / self.cfg.frame_ms;
                if self.silence_run >= hangover_frames {
                    self.close_after_silence(emit);
                }
            }
            if self.in_speech && self.current.len() as f32 >= self.cfg.max_utt_s * self.rate as f32
            {
                self.close_with_reason(emit, true);
            }
        }
        self.samples_seen += frame.len() as u64;
    }

    /// Trim most of the trailing silence, keep a ~200 ms tail, and close.
    fn close_after_silence(&mut self, emit: &mut impl FnMut(Segment)) {
        let keep_tail = self.rate * 200 / 1000;
        let hang = self.silence_run * self.frame;
        let cut = hang.saturating_sub(keep_tail).min(self.current.len());
        let newlen = self.current.len() - cut;
        self.current.truncate(newlen);
        self.close(emit);
    }

    fn close(&mut self, emit: &mut impl FnMut(Segment)) {
        self.close_with_reason(emit, false);
    }

    fn close_with_reason(&mut self, emit: &mut impl FnMut(Segment), forced_split: bool) {
        let samples = std::mem::take(&mut self.current);
        self.in_speech = false;
        self.speech_run = 0;
        self.silence_run = 0;
        self.preroll.clear();
        let min_len = self.rate * self.cfg.min_utt_ms / 1000;
        if samples.len() >= min_len {
            let start_s = self.utt_start_sample as f64 / self.rate as f64;
            let end_s = start_s + samples.len() as f64 / self.rate as f64;
            emit(Segment {
                samples,
                rate: self.rate,
                start_s,
                end_s,
                forced_split,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_silence_override_preserves_shared_defaults() {
        let shared = VadConfig::default();
        let discord = shared.clone().with_end_silence_ms(1200);
        assert_eq!(shared.hangover_ms, 700);
        assert_eq!(discord.hangover_ms, 1200);
        assert_eq!(discord.frame_ms, 20);
        assert_eq!(discord.start_frames, 3);
        assert_eq!(discord.preroll_ms, 240);
        assert_eq!(discord.min_utt_ms, 300);
        assert_eq!(discord.max_utt_s, 28.0);
        assert_eq!(discord.ratio, shared.ratio);
        assert_eq!(discord.abs_floor, shared.abs_floor);
    }

    // Was `committed_prefix_never_includes_a_discarded_silence_tail`: the
    // capture used to withhold all trailing silence beyond the kept ~200 ms
    // tail, so a streaming recognizer never heard enough silence after the
    // last word to emit it (Voxtral's text runs 480 ms behind its audio).
    // Now the trailing silence is handed out as it happens and the final
    // Segment is a prefix of what was handed out; the rest is exactly the
    // silence the close trimmed.
    #[test]
    fn capture_is_the_segment_followed_by_only_its_trimmed_silence() {
        let mut segmenter = Segmenter::new(16_000, VadConfig::default());
        let mut final_segments = Vec::new();
        let mut fed = Vec::new();
        let mut start = None;
        // Silence resumes once, so that silence becomes part of the
        // utterance; the final 700 ms hangover still keeps only 200 ms.
        for (loud, frames) in [
            (false, 30),
            (true, 40),
            (false, 25),
            (true, 30),
            (false, 35),
        ] {
            for _ in 0..frames {
                segmenter.push(&vec![if loud { 0.25 } else { 0.0 }; 320], &mut |s| {
                    final_segments.push(s)
                });
                if let Some((at, captured)) = segmenter.captured() {
                    assert_eq!(*start.get_or_insert(at), at);
                    assert!(captured.len() >= fed.len());
                    assert_eq!(&captured[..fed.len()], fed.as_slice());
                    fed.extend_from_slice(&captured[fed.len()..]);
                }
            }
        }
        assert_eq!(final_segments.len(), 1);
        let final_pcm = &final_segments[0].samples;
        assert_eq!(&fed[..final_pcm.len()], final_pcm.as_slice());
        // 34 silent frames were handed out before the 35th closed it; the
        // Segment kept 10 of them (200 ms).
        assert_eq!(fed.len() - final_pcm.len(), 24 * 320);
        assert!(fed[final_pcm.len()..].iter().all(|x| *x == 0.0));
        assert!(final_pcm[final_pcm.len() - 3200..]
            .iter()
            .all(|x| *x == 0.0));
        assert_eq!(final_pcm[final_pcm.len() - 3201], 0.25);
        assert!(segmenter.captured().is_none());
    }

    #[test]
    fn an_early_end_waits_for_its_silence_and_keeps_the_same_tail() {
        let mut segmenter = Segmenter::new(16_000, VadConfig::default());
        let mut segments = Vec::new();
        let mut frames = |segmenter: &mut Segmenter, loud: bool, n: usize| {
            for _ in 0..n {
                segmenter.push(&vec![if loud { 0.25 } else { 0.0 }; 320], &mut |s| {
                    segments.push(s)
                });
            }
        };
        frames(&mut segmenter, false, 30);
        frames(&mut segmenter, true, 40);
        frames(&mut segmenter, false, 14);
        let mut early = Vec::new();
        assert!(!segmenter.end_if_silent(300, &mut |s| early.push(s)));
        frames(&mut segmenter, false, 1);
        assert!(segmenter.end_if_silent(300, &mut |s| early.push(s)));
        assert_eq!(early.len(), 1);
        let pcm = &early[0].samples;
        // The same ~200 ms tail the hangover close keeps.
        assert!(pcm[pcm.len() - 3200..].iter().all(|x| *x == 0.0));
        assert_eq!(pcm[pcm.len() - 3201], 0.25);
        assert!(segmenter.captured().is_none());
        assert!(!segmenter.end_if_silent(300, &mut |s| early.push(s)));
        drop(frames);
        assert!(segments.is_empty(), "the hangover never closed it as well");
    }
    #[cfg(feature = "hear")]
    use crate::hear::operations::to_hear_rate;
    use crate::hear::operations::{CAPTURE_RATE, HEAR_RATE};
    use crate::turntaking::{self, SpeechFilter};

    /// `secs` of a 220 Hz tone at `amp`, at the segmenter's rate.
    fn tone(secs: f32, amp: f32) -> Vec<f32> {
        let n = (HEAR_RATE as f32 * secs) as usize;
        (0..n)
            .map(|i| amp * (i as f32 * 2.0 * std::f32::consts::PI * 220.0 / HEAR_RATE as f32).sin())
            .collect()
    }

    fn silence(secs: f32) -> Vec<f32> {
        vec![0.0; (HEAR_RATE as f32 * secs) as usize]
    }

    fn segment_all(chunks: &[Vec<f32>]) -> Vec<Segment> {
        // Recorded clips are decoded straight to 16 kHz, so the segmenter runs
        // at the model's rate and no resample is needed at all.
        let mut segmenter = Segmenter::new(HEAR_RATE, VadConfig::default());
        let mut out = Vec::new();
        for chunk in chunks {
            segmenter.push(chunk, &mut |s| out.push(s));
        }
        segmenter.flush(&mut |s| out.push(s));
        out
    }

    #[test]
    fn two_bursts_separated_by_silence_are_two_utterances() {
        let segments = segment_all(&[
            silence(1.0),
            tone(1.2, 0.3),
            silence(1.2),
            tone(1.0, 0.3),
            silence(1.2),
        ]);
        assert_eq!(segments.len(), 2, "one utterance per burst");
        assert!(segments[0].dur_s() > 0.6, "{:?}", segments[0].dur_s());
        assert!(
            segments[1].start_s > segments[0].end_s,
            "utterance clocks must advance monotonically"
        );
        // Timestamps are stream-relative: the second burst starts around 3.4 s.
        assert!(
            (segments[1].start_s - 3.4).abs() < 0.5,
            "second utterance at {:.2}s",
            segments[1].start_s
        );
    }

    /// Why the filter's `min_dur_s` exists on TOP of the segmenter's
    /// `min_utt_ms`, and why its default is 0.6 s.
    ///
    /// The segmenter's own minimum measures the PADDED segment: 240 ms of
    /// pre-roll (so a soft onset is not clipped) plus the speech plus the
    /// ~200 ms hangover tail it keeps. A 50 ms click therefore comes out as
    /// roughly half a second of audio and sails past `min_utt_ms = 300`. That
    /// is the "sub-second blips trigger the VAD; 0.46 s ones observed" note
    /// `converse` shipped with -- 0.46 s is padding, not speech. The audio-only
    /// filter is what actually catches it, before the audio tower is paid for.
    #[test]
    fn a_click_survives_the_segmenter_and_is_caught_by_the_filter() {
        let segments = segment_all(&[silence(1.0), tone(0.05, 0.4), silence(1.2)]);
        assert_eq!(segments.len(), 1, "the segmenter does emit the padded blip");
        let dur = segments[0].dur_s();
        assert!(
            (0.3..0.6).contains(&dur),
            "a click comes out as padding-sized, got {dur:.2}s"
        );
        let filter = SpeechFilter::default();
        assert_eq!(
            turntaking::audio_drop_reason(dur, 0, &filter, None),
            Some("too-short-segment"),
            "{dur:.2}s must not reach the model"
        );
        // ...and real speech still gets through the same filter.
        let real = segment_all(&[silence(1.0), tone(1.2, 0.3), silence(1.2)]);
        assert_eq!(real.len(), 1);
        assert_eq!(
            turntaking::audio_drop_reason(real[0].dur_s(), 0, &filter, None),
            None
        );
    }

    /// The half-duplex hold, from the ears' side: audio that arrives while the
    /// mouth is speaking is DISCARDED, and the open utterance is abandoned as
    /// presumed self-echo. Nothing here closes a stream — the clock advances
    /// through the hold so later timestamps stay stream-relative.
    #[test]
    fn a_pause_discards_our_own_voice_without_stopping_the_clock() {
        // Recorded clips are decoded straight to 16 kHz, so the segmenter runs
        // at the model's rate and no resample is needed at all.
        let mut segmenter = Segmenter::new(HEAR_RATE, VadConfig::default());
        let mut heard = Vec::new();
        segmenter.push(&silence(1.0), &mut |s| heard.push(s));
        // Speech starts...
        segmenter.push(&tone(0.5, 0.3), &mut |s| heard.push(s));
        // ...and the mouth opens. Everything from here is our own voice.
        let held = tone(2.0, 0.3);
        segmenter.pause_skip(held.len() as u64);
        segmenter.push(&silence(1.2), &mut |s| heard.push(s));
        segmenter.flush(&mut |s| heard.push(s));
        assert!(
            heard.is_empty(),
            "self-echo must not reach the model: {} utterance(s)",
            heard.len()
        );

        // The stream clock still advanced across the hold, so the next real
        // utterance is stamped where it actually happened.
        segmenter.push(&tone(1.2, 0.3), &mut |s| heard.push(s));
        segmenter.push(&silence(1.2), &mut |s| heard.push(s));
        assert_eq!(heard.len(), 1);
        assert!(
            heard[0].start_s > 3.0,
            "clock must survive the hold, got {:.2}s",
            heard[0].start_s
        );
    }

    /// The live segmenter runs at the CAPTURE rate, so a Soma frame is a whole
    /// number of segmenter samples with nothing resampled on the hot path and
    /// nothing to drift. Only the finished utterance is resampled.
    #[test]
    fn the_capture_frame_and_the_segmenter_agree_on_the_clock() {
        assert_eq!(CAPTURE_RATE, soma_client::SAMPLE_RATE as usize);
        assert_eq!(
            soma_client::FRAME_SAMPLES as u32 * 1_000 / soma_client::SAMPLE_RATE,
            soma_client::FRAME_MS
        );
        // One capture frame advances the 20 ms VAD frame exactly four times.
        let cfg = VadConfig::default();
        let vad_frame = CAPTURE_RATE * cfg.frame_ms / 1000;
        assert_eq!(soma_client::FRAME_SAMPLES % vad_frame, 0);
        assert_eq!(soma_client::FRAME_SAMPLES / vad_frame, 4);
    }

    /// A capture-rate utterance is resampled ONCE, whole, and comes out the
    /// right length — the property a per-frame resample would break.
    #[test]
    #[cfg(feature = "hear")]
    fn a_finished_utterance_resamples_to_the_model_rate_in_one_piece() {
        let secs = 1.5f64;
        let at_capture: Vec<f32> = (0..(CAPTURE_RATE as f64 * secs) as usize)
            .map(|i| {
                (i as f32 * 2.0 * std::f32::consts::PI * 220.0 / CAPTURE_RATE as f32).sin() * 0.3
            })
            .collect();
        let at_model = to_hear_rate(&at_capture, CAPTURE_RATE).unwrap();
        let expected = (HEAR_RATE as f64 * secs) as usize;
        // MEASURED (2026-08-27, mary's `resample_to_16k`, 1.5 s at 24 kHz ->
        // 16 kHz): 23828 of an expected 24000, i.e. ~172 samples / ~11 ms
        // short. That is the resampler's own startup delay, which the helper
        // skips from the FRONT without extending the tail, so the loss lands
        // at the END of the utterance -- inside the VAD's ~200 ms hangover
        // tail, which is why it is harmless here. It is also constant per
        // CALL, which is the whole reason this runs once per utterance
        // instead of once per 80 ms frame: per frame it would be ~11 ms lost
        // out of every 80 ms.
        assert!(
            at_model.len() <= expected,
            "resampling must never invent audio: {} > {expected}",
            at_model.len()
        );
        assert!(
            expected - at_model.len() < 300,
            "{} samples, expected ~{expected} (startup-delay loss should stay \
             under ~20 ms)",
            at_model.len()
        );
        // Already at the model rate: an identity, not a round trip through the
        // resampler.
        let same = to_hear_rate(&at_model, HEAR_RATE).unwrap();
        assert_eq!(same, at_model);
    }

    #[test]
    fn room_far_field_vad_opens_on_minus_48_dbfs_speech_and_normalizes_safely() {
        let sr = 16_000usize;
        // 0.6 s of -68 dBFS room floor (amp ~ 0.00056), 0.8 s of -48 dBFS far speech
        // (amp ~ 0.0056 -> RMS ~ 0.0040), 1.0 s of -68 dBFS room floor.
        let mut audio = Vec::with_capacity(sr * 24 / 10);
        for i in 0..(sr * 6 / 10) {
            let n = if i % 2 == 0 { 0.0004 } else { -0.0004 };
            audio.push(n);
        }
        for i in 0..(sr * 8 / 10) {
            let tone = 0.0056 * (2.0 * std::f32::consts::PI * 240.0 * (i as f32) / sr as f32).sin();
            audio.push(tone);
        }
        for i in 0..sr {
            let n = if i % 2 == 0 { 0.0004 } else { -0.0004 };
            audio.push(n);
        }

        // Default close-mic VAD (abs_floor = 0.008 ~ -42 dBFS) misses -48 dBFS far speech.
        let mut def_seg = Segmenter::new(sr, VadConfig::default());
        let mut def_out = Vec::new();
        def_seg.push(&audio, &mut |s| def_out.push(s));
        def_seg.flush(&mut |s| def_out.push(s));
        assert!(def_out.is_empty(), "default close-mic VAD should stay closed at -48 dBFS");

        // Far-field room VAD opens cleanly on the exact same -48 dBFS speech.
        let mut room_seg = Segmenter::new(sr, VadConfig::room_far_field());
        let mut room_out = Vec::new();
        room_seg.push(&audio, &mut |s| room_out.push(s));
        room_seg.flush(&mut |s| room_out.push(s));
        assert_eq!(room_out.len(), 1, "room_far_field VAD must capture -48 dBFS speech");

        // Normalization lifts far-field speech toward ROOM_TARGET_RMS (-24 dBFS) with zero clipping.
        let norm = normalize_room_segment_rms(&room_out[0].samples, ROOM_TARGET_RMS, ROOM_MAX_GAIN_DB);
        assert_eq!(norm.len(), room_out[0].samples.len());
        let peak = norm.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        let rms = (norm.iter().map(|&s| f64::from(s) * f64::from(s)).sum::<f64>()
            / norm.len() as f64)
            .sqrt() as f32;
        assert!(peak <= 0.95 && peak.is_finite(), "peak exceeded ceiling: {peak}");
        assert!(rms > 0.035 && rms < 0.09, "normalized RMS out of sweet spot: {rms}");

        // Digital silence stays untouched (never boosted into noise).
        let silent = normalize_room_segment_rms(&vec![0.0; 1600], ROOM_TARGET_RMS, ROOM_MAX_GAIN_DB);
        assert!(silent.iter().all(|&s| s == 0.0));
    }
}
