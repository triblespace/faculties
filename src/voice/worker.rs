//! The resident speech worker: one synthesizer on a thread of its own, asked
//! for sentences by whichever output plays them.
//!
//! The owner starts one ([`SpeechWorker::start`]) and hands clones of the
//! handle to every place that speaks (the Discord call, a body's speaker), so
//! the model is loaded once and its sentences queue in the order they were
//! asked for. A sentence's PCM (24 kHz mono, [`SAMPLE_RATE`]) leaves the thread
//! as it is decoded ([`Synthesis`]).

use crate::voice::options::SpeechOptions;
use crate::voice::synthesis::{prebuffer_target_secs, ModelSources, Synthesizer};
use anyhow::{anyhow, Result};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

/// The longest piece of a line the synthesizer is given at once, about thirty
/// seconds of speech ([`pieces`]). A line up to this long is one generation,
/// so its cadence runs across its sentences; a longer one is cut between
/// sentences, never inside one.
pub const MAX_PIECE_CHARS: usize = 400;
/// A measured synthesis rate (seconds of audio per second) at or above which
/// a sentence starts playing on its first hop. Breeze in four-bit runs at about
/// 2; below this the prebuffer keeps its margin, e.g. when hearing shares the GPU.
pub const FAST_ENOUGH_RATE: f64 = 1.5;
/// The synthesizer's PCM: 24 kHz mono.
pub const SAMPLE_RATE: u32 = mary::speak::SpeakStream::SAMPLE_RATE;

/// What the synthesizer is asked to speak: a say request's words and
/// delivery, or a piece of them.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedSpeech {
    pub text: String,
    pub options: SpeechOptions,
}

impl QueuedSpeech {
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.text.trim().is_empty(),
            "a line to say must not be empty"
        );
        self.options.validate()
    }

    pub fn pieces(&self) -> Vec<Self> {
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

/// The pieces a line is synthesized in: whole sentences packed in order into
/// pieces of at most [`MAX_PIECE_CHARS`], so an ordinary reply is a single
/// generation and its cadence is not reset at every sentence (JP, 2026-10-10,
/// on the walk: "it feels a bit like the cadence might still be
/// sentence-wise"). A sentence ends after an end mark followed by a space or
/// a line break; a sentence longer than the limit is a piece of its own. A
/// line with no such mark is one sentence.
pub fn pieces(text: &str) -> Vec<String> {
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

/// The resident synthesizer, on a thread of its own: the model is loaded
/// once, before the first line, and never crosses a thread. A sentence's PCM
/// leaves the thread as it is decoded.
#[derive(Clone)]
pub struct SpeechWorker {
    pub(crate) requests: std::sync::mpsc::Sender<Request>,
    /// The rate the last complete sentence was synthesized at, in seconds of
    /// audio per second, once one was measured.
    pub(crate) rate: Arc<std::sync::Mutex<Option<f64>>>,
}

pub(crate) enum Request {
    Ready(oneshot::Sender<Result<()>>),
    Speak(QueuedSpeech, mpsc::UnboundedSender<Piece>),
}

/// What the speech thread sends of one sentence, in order: its estimated
/// length in seconds, its PCM as it is decoded with when it was, and how its
/// synthesis ended.
pub(crate) enum Piece {
    Estimate(f32),
    Pcm(Vec<f32>, std::time::Instant),
    End(Result<(), Unspoken>),
}

/// Why a line was not synthesized.
#[derive(Debug)]
pub enum Unspoken {
    /// This line cannot be spoken; the next one may.
    Line(anyhow::Error),
    /// The synthesizer is gone: a panic ended it (and may have left the
    /// model's lock poisoned), or its thread stopped.
    Synthesizer(anyhow::Error),
}

/// What the speech thread speaks with: the resident synthesizer, or a
/// stand-in in the tests.
pub trait Voicing {
    type Utterance: Utterance;
    /// Load the model, before the first line.
    fn prime(&self) -> Result<()>;
    /// Start synthesizing `text`: its estimated length in seconds, and its
    /// PCM to come.
    fn start(&self, text: &str, options: &SpeechOptions) -> Result<(f32, Self::Utterance)>;
}

/// One sentence's PCM as it is decoded.
pub trait Utterance {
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
    pub fn start(sources: ModelSources) -> Self {
        Self::spawn(move || Synthesizer::new(sources))
    }

    /// The speech thread, speaking with what `make` builds on it.
    pub fn spawn<V: Voicing>(make: impl FnOnce() -> V + Send + 'static) -> Self {
        let (requests, inbox) = std::sync::mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("speech".to_owned())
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

    pub async fn ready(&self) -> Result<()> {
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
    pub fn request(&self, request: QueuedSpeech) -> Synthesis {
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
pub struct Synthesis {
    pub(crate) pieces: Option<mpsc::UnboundedReceiver<Piece>>,
    pub(crate) requested: std::time::Instant,
    /// Its estimated length in seconds, once the speech thread has begun it.
    pub(crate) estimate: f32,
    pub(crate) production: Production,
    /// The speaker's last measured synthesis rate, shared by its sentences.
    pub(crate) rate: Arc<std::sync::Mutex<Option<f64>>>,
    pub(crate) ended: bool,
}

impl Synthesis {
    /// The sentence's next PCM as it is decoded; `None` once all of it came.
    pub async fn next(&mut self) -> Result<Option<Vec<f32>>, Unspoken> {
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
    pub async fn prebuffer(&mut self) -> Result<Vec<f32>, Unspoken> {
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
pub(crate) struct Production {
    pub(crate) first: Option<std::time::Instant>,
    pub(crate) latest: Option<std::time::Instant>,
    pub(crate) samples_after_first: usize,
}

impl Production {
    pub(crate) fn observe(&mut self, samples: usize, at: std::time::Instant) {
        if self.first.is_none() {
            self.first = Some(at);
        } else {
            self.samples_after_first += samples;
            self.latest = Some(at);
        }
    }

    pub(crate) fn rate(&self) -> Option<f64> {
        let wall = self.latest?.duration_since(self.first?).as_secs_f64();
        (wall > 0.0).then(|| self.samples_after_first as f64 / f64::from(SAMPLE_RATE) / wall)
    }
}
