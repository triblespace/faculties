//! Explicit resident speech backend, drained into existing audio/host sinks.
use super::options::SpeechOptions;
use anybytes::Bytes;
use anyhow::{ensure, Context, Result};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[cfg(feature = "voice")]
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub enum ModelSources {
    Qwen3Tts {
        pile: PathBuf,
        reference_wav: PathBuf,
        reference_text: PathBuf,
        reference_codes: PathBuf,
        #[cfg(feature = "voice")]
        variant: mary::speak::Qwen3TtsVariant,
    },
    Breeze(BreezeSources),
    /// Retain a launcher error until a caller explicitly primes/synthesizes.
    /// Discovery/construction remains inert; this never selects another model.
    Invalid(String),
}

#[derive(Clone)]
pub struct BreezeSources {
    /// The pile whose model collection (`TRIBLESPACE_COLLECTION_MODELS`)
    /// holds Breeze's `nvfp4` root. Every weight is copied to the device.
    pub pile: PathBuf,
    /// Optional already-open shared storage (for in-process hosts such as
    /// `erlkonig-owner`) so Breeze reads both `files:` references and the
    /// workspace's `models` collection through the host's single open pile.
    pub storage: Option<crate::storage::Storage>,
    pub reference_wav: ReferenceSource,
    pub reference_text: ReferenceSource,
    /// Where the clip's encoded codes are kept between starts, so a start
    /// reads them back instead of encoding the clip on the CPU again (21 to
    /// 24 s on sky for the live clip). `FACULTIES_BREEZE_REFERENCE_CACHE`
    /// names it; empty disables it; unset means
    /// `$XDG_CACHE_HOME/faculties/breeze-reference` or
    /// `~/.cache/faculties/breeze-reference`, like the other faculty caches.
    /// The files are keyed by the clip's bytes, transcript, encoder weights
    /// and encoder version, never by where the clip was read from, so one
    /// directory serves every binary, every voice and both kinds of
    /// [`ReferenceSource`].
    pub reference_cache: Option<PathBuf>,
    pub direction: Option<String>,
    pub cfg_scale: f32,
}

impl std::fmt::Debug for BreezeSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BreezeSources")
            .field("pile", &self.pile)
            .field("storage", &self.storage.is_some())
            .field("reference_wav", &self.reference_wav)
            .field("reference_text", &self.reference_text)
            .field("reference_cache", &self.reference_cache)
            .field("direction", &self.direction)
            .field("cfg_scale", &self.cfg_scale)
            .finish()
    }
}

/// Where a Breeze reference input is read from: a host path, or a Files
/// selector written `files:<hex>` (an entity, single-file import or content
/// hash, as `files get` takes it), read from the faculty's own pile so the
/// voice does not depend on one host's disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReferenceSource {
    Path(PathBuf),
    /// The normalized selector, without its `files:` prefix.
    Files(String),
}

impl ReferenceSource {
    /// Parse a launcher value without any I/O. A `files:` value must be a
    /// well-formed selector; whether it names exactly one file is decided
    /// when it is read, and a miss is an error, never a fallback.
    fn parse(value: OsString) -> Result<Self> {
        match value.to_str().and_then(|text| text.strip_prefix("files:")) {
            Some(selector) => Ok(Self::Files(crate::files::normalize_selector(selector)?)),
            None => Ok(Self::Path(PathBuf::from(value))),
        }
    }
}

impl std::fmt::Display for ReferenceSource {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(path) => write!(formatter, "{}", path.display()),
            Self::Files(selector) => write!(formatter, "files:{selector}"),
        }
    }
}

#[cfg(feature = "voice-breeze")]
impl BreezeSources {
    /// The reference clip's bytes and its transcript, each read once from
    /// where it is named. Selectors are resolved through Files on `pile` with
    /// the ambient routes and key, as every faculty reads its pile.
    pub(crate) fn read_reference(&self) -> Result<(anybytes::Bytes, String)> {
        let files = [&self.reference_wav, &self.reference_text]
            .iter()
            .any(|source| matches!(source, ReferenceSource::Files(_)))
            .then(|| {
                let storage = self.storage.clone().unwrap_or_else(|| {
                    crate::storage::Storage::shared(self.pile.clone(), None)
                });
                crate::files::operations::Files::with_storage(storage)
            });
        let read = |source: &ReferenceSource, what: &str| -> Result<anybytes::Bytes> {
            match source {
                ReferenceSource::Path(path) => {
                    Ok(mary::models::breeze::reference::read_wav_bytes(path)
                        .with_context(|| format!("read Breeze reference {what} {source}"))?
                        .into())
                }
                ReferenceSource::Files(selector) => files
                    .as_ref()
                    .expect("a Files reader exists for a files: source")
                    .get(selector)
                    .and_then(|export| {
                        // A reference chosen from a partial read could be the
                        // wrong version of the file, so a read with unread
                        // support refuses and names it.
                        if export.notes.is_empty() {
                            Ok(export.value.bytes)
                        } else {
                            Err(crate::storage::with_unread_notes(
                                anyhow::anyhow!("the reference is not fully readable here"),
                                &export.notes,
                            ))
                        }
                    })
                    .with_context(|| {
                        format!(
                            "read Breeze reference {what} {source} from {}",
                            self.pile.display()
                        )
                    }),
            }
        };
        let wav = read(&self.reference_wav, "WAV")?;
        let text = read(&self.reference_text, "transcript")?;
        let text = String::from_utf8(text.as_ref().to_vec()).with_context(|| {
            format!(
                "Breeze reference transcript {} is not UTF-8",
                self.reference_text
            )
        })?;
        Ok((wav, text))
    }
}
impl ModelSources {
    /// Capture launcher configuration without opening any file or device.
    /// `pile` is the faculty's own pile, whose model collection Breeze reads.
    pub fn from_environment(pile: Option<&Path>) -> Self {
        Self::from_lookup(&|name| std::env::var_os(name), &crate::model_dir(), pile)
            .unwrap_or_else(|error| Self::Invalid(error.to_string()))
    }

    /// Capture launcher configuration from explicit `overrides` (falling back
    /// to process environment) and optional already-open `storage`, without
    /// mutating `std::env` or opening any file or device.
    pub fn from_settings(
        overrides: &std::collections::BTreeMap<String, String>,
        pile: Option<&Path>,
        storage: Option<crate::storage::Storage>,
    ) -> Self {
        let model_dir = overrides
            .get("FACULTIES_MODEL_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(crate::model_dir);
        let effective_pile = pile.or_else(|| storage.as_ref().map(|s| s.path()));
        let mut parsed = Self::from_lookup(
            &|name| {
                overrides
                    .get(name)
                    .map(OsString::from)
                    .or_else(|| std::env::var_os(name))
            },
            &model_dir,
            effective_pile,
        )
        .unwrap_or_else(|error| Self::Invalid(error.to_string()));
        if let Self::Breeze(ref mut breeze) = parsed {
            breeze.storage = storage;
        }
        parsed
    }

    fn from_lookup(
        get: &impl Fn(&str) -> Option<OsString>,
        directory: &Path,
        pile: Option<&Path>,
    ) -> Result<Self> {
        let backend = get("FACULTIES_VOICE_BACKEND").unwrap_or_else(|| "qwen3tts".into());
        match backend.to_str() {
            Some("qwen3tts") => Ok(Self::Qwen3Tts {
                pile: get("QWEN3TTS_PILE")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| directory.join("qwen3tts.pile")),
                reference_wav: directory.join("ref_voice_v2_24k.wav"),
                reference_text: directory.join("ref_voice_v2.txt"),
                reference_codes: directory.join("ref_voice_v2_code.npy"),
                #[cfg(feature = "voice")]
                variant: if get("MARY_SPEAK_MODEL").as_deref() == Some(std::ffi::OsStr::new("0.6b"))
                {
                    mary::speak::Qwen3TtsVariant::Base0_6B
                } else {
                    mary::speak::Qwen3TtsVariant::Base1_7B
                },
            }),
            Some("breeze") => {
                let text = |name: &str| -> Result<String> {
                    let value = get(name).with_context(|| format!("Breeze requires {name}"))?;
                    let value = value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("{name} must be UTF-8"))?;
                    ensure!(!value.trim().is_empty(), "{name} must not be blank");
                    Ok(value)
                };
                let reference = |name: &str| -> Result<ReferenceSource> {
                    let value = get(name).with_context(|| format!("Breeze requires {name}"))?;
                    ensure!(!value.is_empty(), "{name} must not be empty");
                    ReferenceSource::parse(value).with_context(|| name.to_owned())
                };
                let direction = get("FACULTIES_BREEZE_DIRECTION")
                    .map(|_| text("FACULTIES_BREEZE_DIRECTION"))
                    .transpose()?;
                let cfg_scale = get("FACULTIES_BREEZE_CFG_SCALE")
                    .map(|_| {
                        text("FACULTIES_BREEZE_CFG_SCALE")?
                            .parse::<f32>()
                            .context("FACULTIES_BREEZE_CFG_SCALE must be numeric")
                    })
                    .transpose()?
                    .unwrap_or(1.0);
                ensure!(
                    cfg_scale.is_finite() && cfg_scale > 0.0,
                    "Breeze CFG scale must be finite and positive"
                );
                ensure!(
                    cfg_scale == 1.0 || direction.is_some(),
                    "non-unit Breeze CFG requires an explicit direction"
                );
                let pile = pile
                    .context(
                        "Breeze reads its model from the pile's model collection; it needs a pile",
                    )?
                    .to_path_buf();
                let reference_cache = match get("FACULTIES_BREEZE_REFERENCE_CACHE") {
                    Some(value) if value.is_empty() => None,
                    Some(value) => Some(PathBuf::from(value)),
                    None => get("XDG_CACHE_HOME")
                        .map(PathBuf::from)
                        .or_else(|| get("HOME").map(|home| PathBuf::from(home).join(".cache")))
                        .map(|base| base.join("faculties").join("breeze-reference")),
                };
                Ok(Self::Breeze(BreezeSources {
                    pile,
                    storage: None,
                    reference_wav: reference("FACULTIES_BREEZE_REFERENCE_WAV")?,
                    reference_text: reference("FACULTIES_BREEZE_REFERENCE_TEXT")?,
                    reference_cache,
                    direction,
                    cfg_scale,
                }))
            }
            _ => anyhow::bail!("FACULTIES_VOICE_BACKEND must be exactly qwen3tts or breeze"),
        }
    }

    fn check_backend(&self) -> Result<()> {
        match self {
            Self::Invalid(error) => anyhow::bail!("invalid speech configuration: {error}"),
            Self::Breeze(_) if !cfg!(feature = "voice-breeze") => {
                anyhow::bail!("Breeze speech requires a build with the voice-breeze feature")
            }
            _ => Ok(()),
        }
    }
}
#[derive(Clone, Debug)]
pub struct AudioClip {
    pub wav: Bytes,
    pub sample_rate: u32,
    pub sample_count: usize,
}
impl AudioClip {
    /// PCM16 conversion matches Mary's existing WAV writer, but carries bytes
    /// instead of writing an implicit temporary file. Invalid frames fail first.
    pub fn from_samples(samples: &[f32], sample_rate: u32) -> Result<Self> {
        ensure!(!samples.is_empty(), "synthesis returned no audio samples");
        ensure!(
            sample_rate > 0 && sample_rate <= u32::MAX / 2,
            "invalid PCM sample rate"
        );
        ensure!(
            samples.iter().all(|sample| sample.is_finite()),
            "synthesis returned a non-finite sample"
        );
        let data_len = samples
            .len()
            .checked_mul(2)
            .and_then(|size| u32::try_from(size).ok())
            .filter(|size| *size <= u32::MAX - 36)
            .context("PCM clip exceeds RIFF/WAV size limit")?;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            wav.extend_from_slice(&((sample.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
        }
        Ok(Self {
            wav: wav.into(),
            sample_rate,
            sample_count: samples.len(),
        })
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.wav.as_ref())
            .with_context(|| format!("write WAV to {}", path.display()))
    }
    pub fn duration_seconds(&self) -> f64 {
        self.sample_count as f64 / f64::from(self.sample_rate)
    }
}

#[derive(Clone)]
pub struct Synthesizer {
    pub sources: ModelSources,
    #[cfg(feature = "voice")]
    resident: Arc<Mutex<Option<Resident>>>,
}
#[cfg(feature = "voice")]
struct Resident {
    session: mary::speak::Synthesizer,
    reference_seconds: f32,
    reference_chars: usize,
}
impl std::fmt::Debug for Synthesizer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("Synthesizer");
        debug.field("sources", &self.sources);
        #[cfg(feature = "voice")]
        debug.field(
            "resident",
            &self
                .resident
                .lock()
                .map(|resident| resident.is_some())
                .unwrap_or(true),
        );
        debug.finish()
    }
}
impl Synthesizer {
    pub fn new(sources: ModelSources) -> Self {
        Self {
            sources,
            #[cfg(feature = "voice")]
            resident: Arc::new(Mutex::new(None)),
        }
    }
    /// Finite audio synthesis only. Never enumerates, selects, or plays devices,
    /// creates a pause file, writes a journal, or saves audio on the host.
    pub fn synthesize(&self, text: &str) -> Result<AudioClip> {
        self.synthesize_with_options(text, &SpeechOptions::default())
    }
    pub fn synthesize_with_options(
        &self,
        text: &str,
        options: &SpeechOptions,
    ) -> Result<AudioClip> {
        super::operations::validate_text(text)?;
        self.validate_options(options)?;
        self.sources.check_backend()?;
        #[cfg(not(feature = "voice"))]
        anyhow::bail!("speech synthesis requires a build with the `voice` feature");
        #[cfg(feature = "voice")]
        {
            let PreparedSpeech {
                mut stream,
                sample_rate,
                ..
            } = self.start_with_options(text, options)?;
            let mut samples = Vec::new();
            for chunk in stream.by_ref() {
                samples.extend_from_slice(&chunk);
            }
            stream.finish()?;
            AudioClip::from_samples(&samples, sample_rate)
        }
    }
    /// Validate request shape and backend support before any model acquisition.
    pub fn validate_options(&self, options: &SpeechOptions) -> Result<()> {
        options.validate()?;
        if options.is_default() {
            return Ok(());
        }
        match &self.sources {
            ModelSources::Breeze(source) => {
                let direction = if options.clear_direction {
                    None
                } else {
                    options.direction.as_deref().or(source.direction.as_deref())
                };
                let scale = options.cfg_scale.unwrap_or(if options.clear_direction {
                    1.0
                } else {
                    source.cfg_scale
                });
                ensure!(
                    scale.is_finite() && scale > 0.0,
                    "CFG scale must be finite and positive"
                );
                ensure!(
                    scale == 1.0 || direction.is_some_and(|text| !text.trim().is_empty()),
                    "non-unit CFG requires a nonblank direction"
                );
                Ok(())
            }
            ModelSources::Invalid(error) => anyhow::bail!("invalid speech configuration: {error}"),
            _ => anyhow::bail!("delivery options require a Breeze voice"),
        }
    }
    /// Start the resident model loader once, without queuing an utterance.
    /// Construction and MCP discovery remain inert; a streaming caller uses
    /// this immediately before it begins accepting text so model loading can
    /// overlap the arrival of the first sentence.
    pub fn prime(&self) -> Result<()> {
        self.sources.check_backend()?;
        #[cfg(not(feature = "voice"))]
        anyhow::bail!("speech synthesis requires a build with the `voice` feature");
        #[cfg(feature = "voice")]
        {
            let mut resident = self
                .resident
                .lock()
                .map_err(|_| anyhow::anyhow!("resident speech session is poisoned"))?;
            if resident.is_none() {
                *resident = Some(self.load_resident()?);
            }
            Ok(())
        }
    }
    #[cfg(feature = "voice")]
    pub(crate) fn start_with_options(
        &self,
        text: &str,
        options: &SpeechOptions,
    ) -> Result<PreparedSpeech> {
        super::operations::validate_text(text)?;
        self.validate_options(options)?;
        self.prime()?;
        let resident = self
            .resident
            .lock()
            .map_err(|_| anyhow::anyhow!("resident speech session is poisoned"))?;
        let resident = resident.as_ref().expect("initialized above");
        let estimate = estimate_audio_secs(
            text.chars().count(),
            resident.reference_seconds,
            resident.reference_chars,
        );
        let started = std::time::Instant::now();
        let stream = resident
            .session
            .speak_with_options(text, &options.native())?;
        Ok(PreparedSpeech {
            stream,
            sample_rate: mary::speak::SpeakStream::SAMPLE_RATE,
            estimated_seconds: estimate,
            started,
        })
    }

    #[cfg(feature = "voice")]
    fn load_resident(&self) -> Result<Resident> {
        self.sources.check_backend()?;
        let (pile, reference_wav, reference_text, reference_codes, variant) = match &self.sources {
            ModelSources::Qwen3Tts {
                pile,
                reference_wav,
                reference_text,
                reference_codes,
                variant,
            } => (
                pile,
                reference_wav,
                reference_text,
                reference_codes,
                variant,
            ),
            ModelSources::Breeze(source) => {
                #[cfg(feature = "voice-breeze")]
                return Self::load_breeze(source);
                #[cfg(not(feature = "voice-breeze"))]
                {
                    let _ = source;
                    anyhow::bail!("Breeze speech requires a build with the voice-breeze feature");
                }
            }
            ModelSources::Invalid(error) => anyhow::bail!("invalid speech configuration: {error}"),
        };
        let ref_text = std::fs::read_to_string(reference_text)
            .context("read configured reference transcript")?;
        ensure!(!ref_text.trim().is_empty(), "reference transcript is empty");
        // Preflight the reference before Mary's infallible reader sees it.
        let reference = std::fs::read(reference_wav).context("read configured reference WAV")?;
        let (sample_count, sample_rate) = reference_metadata(&reference)?;
        preflight_reference_codes(reference_codes)?;
        let weights = crate::model_storage::with_snapshot(pile, "Qwen3-TTS", |snapshot| {
            mary::speak::Qwen3TtsWeights::from_snapshot(snapshot.clone(), *variant)
                .context("select configured native Qwen3-TTS cohort")
        })?;
        let session = mary::speak::Synthesizer::spawn(
            weights,
            reference_wav,
            ref_text.trim(),
            reference_codes,
        )?;
        Ok(Resident {
            session,
            reference_seconds: sample_count as f32 / sample_rate as f32,
            reference_chars: ref_text.trim().chars().count(),
        })
    }

    #[cfg(feature = "voice-breeze")]
    fn load_breeze(source: &BreezeSources) -> Result<Resident> {
        use mary::models::breeze::{generator::GenerationOptions, resident::BreezeVoiceConfig};
        let (wav, ref_text) = source.read_reference()?;
        // Native FLOAT/PCM16 preflight; never Qwen's PCM16/NPY reference kit.
        let samples = mary::models::breeze::reference::decode_wav(&wav)
            .with_context(|| format!("decode Breeze reference WAV {}", source.reference_wav))?;
        let reference_seconds = samples.len() as f32 / 24_000.0;
        let reference_chars = ref_text.trim().chars().count();
        drop(samples);
        let config = BreezeVoiceConfig {
            quantization: mary::persist::QUANTIZATION_NVFP4.to_owned(),
            lane: mary::models::breeze::PROMPT_LANE,
            reference_wav: wav,
            reference_text: ref_text,
            reference_cache: source.reference_cache.clone(),
            direction: source.direction.clone(),
            options: GenerationOptions {
                cfg_scale: source.cfg_scale,
                ..Default::default()
            },
        };
        config.validate()?;
        // Every weight is copied to the device; nothing stays aliased.
        let session = if let Some(storage) = &source.storage {
            let models = crate::model_storage::models_from_storage(storage)?;
            mary::speak::Synthesizer::spawn_breeze(models, config)?
        } else {
            let models = crate::model_storage::models(&source.pile)?;
            mary::speak::Synthesizer::spawn_breeze(models, config)?
        };
        Ok(Resident {
            session,
            reference_seconds,
            reference_chars,
        })
    }
}
#[cfg(feature = "voice")]
pub(crate) struct PreparedSpeech {
    pub stream: mary::speak::SpeakStream,
    pub sample_rate: u32,
    pub estimated_seconds: f32,
    pub started: std::time::Instant,
}

/// Inspect the 24 kHz mono PCM16 reference shape required by Mary's speech
/// pipeline. Complete chunk lengths are checked before offsets are dereferenced.
#[cfg_attr(not(feature = "voice"), allow(dead_code))]
fn reference_metadata(bytes: &[u8]) -> Result<(usize, u32)> {
    ensure!(
        bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE",
        "reference must be a RIFF/WAVE file"
    );
    let declared = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    ensure!(
        declared
            .checked_add(8)
            .is_some_and(|end| end == bytes.len()),
        "reference RIFF length does not match its bytes"
    );
    let mut offset = 12_usize;
    let mut rate = None;
    let mut samples = None;
    while offset < bytes.len() {
        let header = bytes
            .get(offset..offset + 8)
            .context("truncated WAV chunk header")?;
        let length = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
        let body_start = offset + 8;
        let end = body_start
            .checked_add(length)
            .context("WAV chunk length overflow")?;
        let body = bytes
            .get(body_start..end)
            .context("truncated WAV chunk body")?;
        match &header[..4] {
            b"fmt " => {
                ensure!(body.len() >= 16, "truncated WAV format");
                ensure!(
                    u16::from_le_bytes(body[..2].try_into().unwrap()) == 1
                        && u16::from_le_bytes(body[2..4].try_into().unwrap()) == 1
                        && u16::from_le_bytes(body[14..16].try_into().unwrap()) == 16,
                    "reference must be mono PCM16"
                );
                let value = u32::from_le_bytes(body[4..8].try_into().unwrap());
                ensure!(
                    value == 24_000,
                    "reference clip must be 24 kHz mono PCM16 (got {value} Hz)"
                );
                rate = Some(value);
            }
            b"data" => {
                ensure!(rate.is_some(), "WAV format must precede reference samples");
                ensure!(
                    length > 0 && length % 2 == 0,
                    "reference samples are empty or incomplete"
                );
                samples = Some(length / 2);
            }
            _ => {}
        }
        offset = end
            .checked_add(length & 1)
            .context("WAV padding overflow")?;
        ensure!(offset <= bytes.len(), "truncated WAV chunk padding");
    }
    Ok((
        samples.context("reference has no data chunk")?,
        rate.context("reference has no format chunk")?,
    ))
}

/// Reuse Mary's CPU decoder before model acquisition. Its ordinary assertions
/// become a fixed error here; normal I/O errors keep their original cause.
/// This does not recover abort/OOM or validate new numeric code semantics.
/// Mary later reopens this path, so the launcher must keep the reference kit
/// stable throughout synthesis; preflight does not freeze those host files.
#[cfg(feature = "voice")]
fn preflight_reference_codes(path: &Path) -> Result<()> {
    use mary::models::qwen3tts::config::NUM_CODE_GROUPS;
    let (data, shape) = std::panic::catch_unwind(|| mary::nn::npy::load_npy(path))
        .map_err(|_| {
            anyhow::anyhow!("configured reference codec cache decoder rejected its input")
        })?
        .with_context(|| format!("read configured reference codec cache {}", path.display()))?;
    ensure!(
        shape.len() == 2 && shape[0] > 0 && shape[1] == NUM_CODE_GROUPS,
        "reference codes must have nonempty shape (T, {NUM_CODE_GROUPS}), got {shape:?}"
    );
    let expected = shape[0]
        .checked_mul(NUM_CODE_GROUPS)
        .context("reference code dimensions overflow")?;
    ensure!(
        data.len() == expected,
        "reference code shape needs {expected} values, decoded {}",
        data.len()
    );
    Ok(())
}

/// Estimate an utterance's total audio duration from its character count,
/// calibrated by the reference kit: assume the generated speech runs at the
/// reference clip's chars-per-second. This is the same linear chars→duration
/// model mary's batch F5 path uses to size its mel window
/// (`say::synth_chunk`: `duration = ref_len / ref_chars * gen_chars`). It is
/// an ESTIMATE — the underrun guard in `stream_to_device` catches the cases
/// where reality runs longer.
#[cfg_attr(not(feature = "voice"), allow(dead_code))]
pub(super) fn estimate_audio_secs(gen_chars: usize, ref_secs: f32, ref_chars: usize) -> f32 {
    if ref_chars == 0 {
        return 0.0;
    }
    ref_secs * gen_chars as f32 / ref_chars as f32
}

/// How much audio (seconds) must be buffered before starting playback so
/// synthesis at `production_rate` (audio-seconds produced per wall-second;
/// < 1 is slower than realtime) stays ahead of the playhead for the REST of
/// an utterance totalling `total_est_secs`.
///
/// Derivation: playback starting with `B` seconds buffered has consumed `t`
/// seconds of audio by wall-time `t`, while production has `B + rate·t`
/// ready. Their gap `B − t·(1 − rate)` shrinks linearly (for rate < 1) until
/// production finishes at `t = (T − B)/rate`, so the binding constraint is
/// at the END: `B ≥ T·(1 − rate)` keeps the buffer nonnegative throughout —
/// the EXACT no-underrun bound, not a heuristic. The margin absorbs rate
/// jitter and estimate error (it holds a `margin/rate` cushion at the worst
/// point); the floor keeps the queue from starting starved even when there
/// is no deficit at all.
#[cfg_attr(not(feature = "voice"), allow(dead_code))]
pub(crate) fn prebuffer_target_secs(total_est_secs: f32, production_rate: f32) -> f32 {
    const MARGIN_SECS: f32 = 0.5;
    const FLOOR_SECS: f32 = 0.15;
    let deficit = total_est_secs * (1.0 - production_rate).max(0.0);
    (deficit + MARGIN_SECS).max(FLOOR_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_checks_use_startup_defaults_without_acquiring_or_changing_them() {
        let mut settings = breeze_settings();
        settings.push(("FACULTIES_BREEZE_DIRECTION", "Warm".into()));
        settings.push(("FACULTIES_BREEZE_CFG_SCALE", "3".into()));
        let voice = Synthesizer::new(parse_settings(&settings).unwrap());
        let directed = SpeechOptions {
            direction: Some("Professional".into()),
            cfg_scale: Some(2.0),
            ..Default::default()
        };
        voice.validate_options(&directed).unwrap();
        voice
            .validate_options(&SpeechOptions {
                clear_direction: true,
                ..Default::default()
            })
            .unwrap();
        assert!(voice
            .validate_options(&SpeechOptions {
                direction: Some(" ".into()),
                ..Default::default()
            })
            .is_err());
        voice.validate_options(&SpeechOptions::default()).unwrap();
        let ModelSources::Breeze(source) = &voice.sources else {
            unreachable!()
        };
        assert_eq!(source.direction.as_deref(), Some("Warm"));
        assert_eq!(source.cfg_scale, 3.0);
        let qwen = Synthesizer::new(parse_settings(&[]).unwrap());
        assert!(qwen
            .validate_options(&directed)
            .unwrap_err()
            .to_string()
            .contains("Breeze"));
        assert!(qwen
            .validate_options(&SpeechOptions {
                cfg_scale: Some(1.0),
                ..Default::default()
            })
            .is_err());
        qwen.validate_options(&SpeechOptions::default()).unwrap();
    }

    fn breeze_settings() -> Vec<(&'static str, OsString)> {
        vec![
            ("FACULTIES_VOICE_BACKEND", "breeze".into()),
            (
                "FACULTIES_BREEZE_REFERENCE_WAV",
                "/explicit/preferred-float.wav".into(),
            ),
            (
                "FACULTIES_BREEZE_REFERENCE_TEXT",
                "/explicit/known.txt".into(),
            ),
        ]
    }

    fn parse_settings(settings: &[(&str, OsString)]) -> Result<ModelSources> {
        ModelSources::from_lookup(
            &|key| {
                settings
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.clone())
            },
            Path::new("/qwen-only-model-directory"),
            Some(Path::new("/explicit/self.pile")),
        )
    }

    #[test]
    fn absent_backend_keeps_qwen_and_its_original_reference_kit() {
        match parse_settings(&[]).unwrap() {
            ModelSources::Qwen3Tts {
                pile,
                reference_wav,
                reference_text,
                reference_codes,
                ..
            } => {
                assert_eq!(pile, Path::new("/qwen-only-model-directory/qwen3tts.pile"));
                assert_eq!(
                    reference_wav,
                    Path::new("/qwen-only-model-directory/ref_voice_v2_24k.wav")
                );
                assert_eq!(
                    reference_text,
                    Path::new("/qwen-only-model-directory/ref_voice_v2.txt")
                );
                assert_eq!(
                    reference_codes,
                    Path::new("/qwen-only-model-directory/ref_voice_v2_code.npy")
                );
            }
            _ => panic!("default backend changed"),
        }
    }

    #[test]
    fn backend_names_are_strict_and_errors_do_not_fallback() {
        for name in ["", "Breeze", " breeze", "qwen", "unknown"] {
            assert!(parse_settings(&[("FACULTIES_VOICE_BACKEND", name.into())]).is_err());
        }
        assert!(ModelSources::Invalid("test configuration error".into())
            .check_backend()
            .is_err());
    }

    #[test]
    #[cfg(feature = "voice")]
    fn qwen_variant_switch_preserves_exact_previous_fallback_semantics() {
        for value in [
            None,
            Some("0.6b"),
            Some("1.7b"),
            Some("unknown"),
            Some("0.6B"),
            Some(""),
        ] {
            let settings = value
                .map(|value| vec![("MARY_SPEAK_MODEL", value.into())])
                .unwrap_or_default();
            let ModelSources::Qwen3Tts { variant, .. } = parse_settings(&settings).unwrap() else {
                unreachable!()
            };
            let expected = if value == Some("0.6b") {
                mary::speak::Qwen3TtsVariant::Base0_6B
            } else {
                mary::speak::Qwen3TtsVariant::Base1_7B
            };
            assert_eq!(variant, expected);
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let settings = [("MARY_SPEAK_MODEL", OsString::from_vec(vec![0xff]))];
            let ModelSources::Qwen3Tts { variant, .. } = parse_settings(&settings).unwrap() else {
                unreachable!()
            };
            assert_eq!(variant, mary::speak::Qwen3TtsVariant::Base1_7B);
        }
    }

    #[test]
    fn breeze_configuration_uses_only_its_explicit_assets() {
        let mut settings = breeze_settings();
        settings.push(("QWEN3TTS_PILE", "/must-not-be-used.pile".into()));
        let selected = parse_settings(&settings).unwrap();
        let ModelSources::Breeze(source) = &selected else {
            panic!("wrong backend")
        };
        assert_eq!(source.pile, Path::new("/explicit/self.pile"));
        assert_eq!(
            source.reference_wav,
            ReferenceSource::Path("/explicit/preferred-float.wav".into())
        );
        assert_eq!(
            source.reference_text,
            ReferenceSource::Path("/explicit/known.txt".into())
        );
        assert_eq!(source.cfg_scale, 1.0);
        assert!(source.direction.is_none());
        assert!(
            source.reference_cache.is_none(),
            "no cache without a cache home"
        );
        if cfg!(feature = "voice-breeze") {
            selected.check_backend().unwrap();
        } else {
            assert!(selected
                .check_backend()
                .unwrap_err()
                .to_string()
                .contains("voice-breeze"));
        }
    }

    #[test]
    fn breeze_reference_cache_is_explicit_or_the_faculty_cache_home() {
        let cache = |extra: &[(&'static str, OsString)]| {
            let mut settings = breeze_settings();
            settings.extend_from_slice(extra);
            match parse_settings(&settings).unwrap() {
                ModelSources::Breeze(source) => source.reference_cache,
                _ => panic!("wrong backend"),
            }
        };
        assert_eq!(
            cache(&[("HOME", "/home/someone".into())]),
            Some(PathBuf::from(
                "/home/someone/.cache/faculties/breeze-reference"
            ))
        );
        assert_eq!(
            cache(&[
                ("HOME", "/home/someone".into()),
                ("XDG_CACHE_HOME", "/var/cache/someone".into()),
            ]),
            Some(PathBuf::from(
                "/var/cache/someone/faculties/breeze-reference"
            ))
        );
        assert_eq!(
            cache(&[
                ("HOME", "/home/someone".into()),
                (
                    "FACULTIES_BREEZE_REFERENCE_CACHE",
                    "/staged/run/reference".into()
                ),
            ]),
            Some(PathBuf::from("/staged/run/reference"))
        );
        assert_eq!(
            cache(&[
                ("HOME", "/home/someone".into()),
                ("FACULTIES_BREEZE_REFERENCE_CACHE", "".into()),
            ]),
            None,
            "an empty value disables the cache"
        );
    }

    #[test]
    fn breeze_rejects_missing_paths_without_io() {
        for key in [
            "FACULTIES_BREEZE_REFERENCE_WAV",
            "FACULTIES_BREEZE_REFERENCE_TEXT",
        ] {
            let mut settings = breeze_settings();
            settings.retain(|(name, _)| *name != key);
            assert!(parse_settings(&settings).is_err(), "{key}");
        }
        let settings = breeze_settings();
        let without_pile = ModelSources::from_lookup(
            &|key| {
                settings
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, value)| value.clone())
            },
            Path::new("/qwen-only-model-directory"),
            None,
        );
        assert!(without_pile.is_err(), "Breeze without a pile");
    }

    #[test]
    fn breeze_references_may_name_files_without_io() {
        let mut settings = breeze_settings();
        settings.retain(|(name, _)| !name.starts_with("FACULTIES_BREEZE_REFERENCE_"));
        settings.push((
            "FACULTIES_BREEZE_REFERENCE_WAV",
            "files:BAB38A634A7FFAE95D8DD497D0DD6358".into(),
        ));
        settings.push(("FACULTIES_BREEZE_REFERENCE_TEXT", "files:a7b4".into()));
        let ModelSources::Breeze(source) = parse_settings(&settings).unwrap() else {
            unreachable!()
        };
        assert_eq!(
            source.reference_wav,
            ReferenceSource::Files("bab38a634a7ffae95d8dd497d0dd6358".into())
        );
        assert_eq!(source.reference_text, ReferenceSource::Files("a7b4".into()));
        assert_eq!(
            source.reference_wav.to_string(),
            "files:bab38a634a7ffae95d8dd497d0dd6358"
        );
        for bad in ["files:", "files:not-hex", "files:/tmp/voice.wav"] {
            let mut settings = breeze_settings();
            settings.retain(|(name, _)| *name != "FACULTIES_BREEZE_REFERENCE_WAV");
            settings.push(("FACULTIES_BREEZE_REFERENCE_WAV", bad.into()));
            let error = format!("{:#}", parse_settings(&settings).unwrap_err());
            assert!(error.contains("FACULTIES_BREEZE_REFERENCE_WAV"), "{error}");
            assert!(error.contains("invalid file selector"), "{error}");
        }
    }

    /// A pile holding the reference clip and transcript in Files, with its
    /// key beside it where an ordinary faculty finds it.
    #[cfg(feature = "voice-breeze")]
    fn reference_pile(
        wav: &[u8],
        text: &str,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        triblespace::prelude::Id,
        triblespace::prelude::Id,
    ) {
        crate::test_support::clear_ambient_environment();
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("self.pile");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, None).unwrap();
        let files = crate::files::operations::Files::new(pile.clone(), None);
        let wav = files
            .add_bytes(
                Bytes::from_source(wav.to_vec()),
                "voice.wav",
                "audio/wav",
                &[],
            )
            .unwrap();
        let text = files
            .add_bytes(
                Bytes::from_source(text.as_bytes().to_vec()),
                "voice.txt",
                "text/plain",
                &[],
            )
            .unwrap();
        (directory, pile, wav, text)
    }

    #[cfg(feature = "voice-breeze")]
    fn sources(pile: &Path, wav: ReferenceSource, text: ReferenceSource) -> BreezeSources {
        BreezeSources {
            pile: pile.to_path_buf(),
            storage: None,
            reference_wav: wav,
            reference_text: text,
            reference_cache: None,
            direction: None,
            cfg_scale: 1.0,
        }
    }

    #[test]
    #[cfg(feature = "voice-breeze")]
    fn breeze_reference_from_files_is_the_stored_bytes_and_keys_like_a_path() {
        use mary::models::breeze::reference_cache::ReferenceKey;
        let clip = AudioClip::from_samples(&[0.0, 0.25, -0.25, 0.5], 24_000).unwrap();
        let (directory, pile, wav, text) = reference_pile(clip.wav.as_ref(), "Known words.\n");
        let from_files = sources(
            &pile,
            ReferenceSource::Files(format!("{wav:x}")),
            ReferenceSource::Files(format!("{text:x}")),
        )
        .read_reference()
        .unwrap();
        assert_eq!(from_files.0.as_ref(), clip.wav.as_ref());
        assert_eq!(from_files.1, "Known words.\n");

        let wav_path = directory.path().join("voice.wav");
        let text_path = directory.path().join("voice.txt");
        std::fs::write(&wav_path, clip.wav.as_ref()).unwrap();
        std::fs::write(&text_path, "Known words.\n").unwrap();
        let from_paths = sources(
            &pile,
            ReferenceSource::Path(wav_path),
            ReferenceSource::Path(text_path),
        )
        .read_reference()
        .unwrap();
        assert_eq!(from_paths.0.as_ref(), from_files.0.as_ref());
        assert_eq!(from_paths.1, from_files.1);
        // The reference cache is keyed by what was read, not where from.
        let codec_root = triblespace::prelude::Id::new([7; 16]).unwrap();
        assert_eq!(
            ReferenceKey::new(&from_files.0, from_files.1.trim(), codec_root).to_string(),
            ReferenceKey::new(&from_paths.0, from_paths.1.trim(), codec_root).to_string(),
        );
    }

    #[test]
    #[cfg(feature = "voice-breeze")]
    fn breeze_reference_selector_that_names_no_single_file_fails_naming_it() {
        let clip = AudioClip::from_samples(&[0.0; 4], 24_000).unwrap();
        let (_directory, pile, wav, text) = reference_pile(clip.wav.as_ref(), "Known words.");
        let read = |selector: &str| {
            let error = sources(
                &pile,
                ReferenceSource::Files(selector.to_owned()),
                ReferenceSource::Files(format!("{text:x}")),
            )
            .read_reference()
            .unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains(&format!("files:{selector}")), "{error}");
            error
        };
        // An id no file has.
        let unknown = format!("{:x}", triblespace::prelude::Id::new([0x5a; 16]).unwrap());
        read(&unknown);
        // A prefix two files share: seventeen entity ids must repeat a first
        // hex digit, whatever the ids turn out to be.
        let files = crate::files::operations::Files::new(pile.clone(), None);
        let mut ids = vec![wav, text];
        for index in 0..15_u8 {
            ids.push(
                files
                    .add_bytes(
                        Bytes::from_source(vec![index]),
                        "x.bin",
                        "application/octet-stream",
                        &[],
                    )
                    .unwrap(),
            );
        }
        let firsts: Vec<char> = ids
            .iter()
            .map(|id| format!("{id:x}").chars().next().unwrap())
            .collect();
        let shared = firsts
            .iter()
            .find(|digit| firsts.iter().filter(|other| other == digit).count() > 1)
            .unwrap();
        let error = read(&shared.to_string());
        assert!(error.contains("ambiguous"), "{error}");
    }

    #[test]
    fn breeze_guidance_is_explicit_finite_and_requires_a_direction() {
        for scale in ["NaN", "inf", "0", "-1", "three"] {
            let mut settings = breeze_settings();
            settings.push(("FACULTIES_BREEZE_CFG_SCALE", scale.into()));
            assert!(parse_settings(&settings).is_err(), "{scale}");
        }
        let mut settings = breeze_settings();
        settings.push(("FACULTIES_BREEZE_CFG_SCALE", "3".into()));
        assert!(parse_settings(&settings).is_err());
        settings.push(("FACULTIES_BREEZE_DIRECTION", "Speak softly.".into()));
        let ModelSources::Breeze(source) = parse_settings(&settings).unwrap() else {
            unreachable!()
        };
        assert_eq!(source.cfg_scale, 3.0);
        assert_eq!(source.direction.as_deref(), Some("Speak softly."));
    }

    #[test]
    fn resident_pcm_matches_existing_header_and_clamps_finite_samples() {
        let audio = AudioClip::from_samples(&[-2.0, 0.0, 2.0], 24_000).unwrap();
        assert_eq!(reference_metadata(audio.wav.as_ref()).unwrap(), (3, 24_000));
        assert_eq!(&audio.wav.as_ref()[44..], &[1, 128, 0, 0, 255, 127]);
        assert!(AudioClip::from_samples(&[f32::NAN], 24_000).is_err());
        assert!(AudioClip::from_samples(&[], 24_000).is_err());
        assert!(AudioClip::from_samples(&[0.0], 0).is_err());
    }
    #[test]
    fn malformed_reference_is_rejected_without_panicking() {
        let audio = AudioClip::from_samples(&[0.0; 8], 24_000).unwrap();
        for length in 0..audio.wav.len() {
            assert!(reference_metadata(&audio.wav.as_ref()[..length]).is_err());
        }
        let mut stereo = audio.wav.as_ref().to_vec();
        stereo[22] = 2;
        assert!(reference_metadata(&stereo).is_err());
    }

    #[test]
    fn reference_requires_24_khz_before_model_acquisition() {
        for rate in [16_000, 22_050, 44_100, 48_000] {
            let audio = AudioClip::from_samples(&[0.0; 8], rate).unwrap();
            let error = reference_metadata(audio.wav.as_ref()).unwrap_err();
            assert!(error.to_string().contains("24 kHz"));
        }
        let audio = AudioClip::from_samples(&[0.0; 8], 24_000).unwrap();
        assert_eq!(reference_metadata(audio.wav.as_ref()).unwrap(), (8, 24_000));
    }

    #[test]
    #[cfg(feature = "voice")]
    fn reference_code_preflight_reuses_mary_decoder_without_loading_a_model() {
        use mary::models::qwen3tts::config::NUM_CODE_GROUPS;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reference.npy");
        let missing = preflight_reference_codes(&path).unwrap_err();
        assert_eq!(
            missing.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound,
        );
        mary::nn::npy::save_npy(
            &path,
            &vec![0.0; 2 * NUM_CODE_GROUPS],
            &[2, NUM_CODE_GROUPS],
        )
        .unwrap();
        preflight_reference_codes(&path).unwrap();
        for (data, shape) in [
            (Vec::new(), vec![0, NUM_CODE_GROUPS]),
            (vec![0.0; NUM_CODE_GROUPS], vec![NUM_CODE_GROUPS]),
            (vec![0.0; NUM_CODE_GROUPS - 1], vec![1, NUM_CODE_GROUPS]),
            (vec![0.0; NUM_CODE_GROUPS], vec![1, NUM_CODE_GROUPS - 1]),
        ] {
            mary::nn::npy::save_npy(&path, &data, &shape).unwrap();
            assert!(preflight_reference_codes(&path).is_err());
        }
        // Exercise the existing decoder's magic assertion, not a copied parser.
        std::fs::write(&path, b"not-an-npy-file").unwrap();
        let error = preflight_reference_codes(&path).unwrap_err();
        assert!(error.to_string().contains("decoder rejected"));
    }
}
