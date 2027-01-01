//! One Voxtral device thread. Only PCM and decoded deltas cross its boundary.
//! Each open utterance borrows the same weights and immutable silence prefix,
//! with its own encoder, decoder and token history. Never wait for more audio
//! while holding the device: even a long recording yields every 80 ms.
use anyhow::{anyhow, ensure, Context, Result};
use mary::hear::{Ears, Listening, ProsodyFrames};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, OnceLock};
use std::thread;

pub(crate) const DELAY_MS: usize = 480;
const FRAME: usize = 1280;

/// Cloned during owner preparation, before either listener starts. The first
/// listener loads, the other sees the same readiness or the same failure.
#[derive(Clone, Default)]
pub struct SharedEars(Arc<OnceLock<Result<Worker, String>>>);

impl SharedEars {
    pub(crate) fn same_worker(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Each caller freezes its own authorized snapshot before joining the
    /// worker, even if the other listener has already loaded the weights.
    pub(crate) fn load(
        &self,
        models: mary::model_collection::ModelSnapshot<crate::storage::FacultySnapshot>,
    ) -> Result<Worker> {
        self.start(move || {
            Ears::load(&models, Default::default()).context("load Voxtral from Models")
        })
    }

    fn start<M: Model + 'static>(
        &self,
        load: impl FnOnce() -> Result<M> + Send + 'static,
    ) -> Result<Worker> {
        self.0
            .get_or_init(|| Worker::spawn(load).map_err(|e| format!("{e:#}")))
            .clone()
            .map_err(anyhow::Error::msg)
    }
}

#[derive(Clone)]
pub(crate) struct Worker(Arc<Driver>);

struct Driver {
    tx: mpsc::Sender<Request>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for Driver {
    fn drop(&mut self) {
        let _ = self.tx.send(Request::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum Request {
    Open(bool, mpsc::Sender<u64>),
    Push(u64, Vec<f32>, mpsc::Sender<Result<Delta>>),
    Close(u64, Option<mpsc::Sender<Delta>>),
    Stop,
}

fn stopped() -> anyhow::Error {
    anyhow!("Voxtral worker stopped")
}

impl Worker {
    pub(crate) fn from_path(path: std::path::PathBuf) -> Result<Self> {
        Self::spawn(move || {
            let models = crate::model_storage::models(&path)?;
            Ears::load(&models, Default::default()).context("load Voxtral from pile")
        })
    }

    fn spawn<M: Model + 'static>(
        load: impl FnOnce() -> Result<M> + Send + 'static,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel();
        let (ready, wait) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("voxtral".into())
            .stack_size(64 << 20)
            .spawn(move || {
                let model = match load() {
                    Ok(model) => model,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let _ = ready.send(Ok(()));
                let mut next = 0;
                let mut streams = HashMap::new();
                for request in rx {
                    match request {
                        Request::Open(prosody, reply) => {
                            let stream = model.listen(prosody);
                            if reply.send(next).is_ok() {
                                streams.insert(next, stream);
                                next += 1;
                            }
                        }
                        Request::Push(id, samples, reply) => {
                            let _ = reply.send(streams.get_mut(&id).unwrap().push(&samples));
                        }
                        Request::Close(id, reply) => {
                            let stream = streams.remove(&id).unwrap();
                            if let Some(reply) = reply {
                                let _ = reply.send(stream.finish());
                            }
                        }
                        Request::Stop => break,
                    }
                }
            })?;
        let worker = Self(Arc::new(Driver {
            tx,
            thread: Some(thread),
        }));
        wait.recv().context("Voxtral worker exited during load")??;
        Ok(worker)
    }

    pub(crate) fn listen(&self, prosody: bool) -> Result<Stream> {
        let (tx, rx) = mpsc::channel();
        self.send(Request::Open(prosody, tx))?;
        Ok(Stream {
            worker: self.clone(),
            id: Some(rx.recv().map_err(|_| stopped())?),
            output: Delta::default(),
        })
    }

    fn send(&self, request: Request) -> Result<()> {
        self.0.tx.send(request).map_err(|_| stopped())
    }
}

pub(crate) struct Stream {
    worker: Worker,
    id: Option<u64>,
    pub output: Delta,
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = self.worker.send(Request::Close(id, None));
        }
    }
}

impl Stream {
    pub fn push(&mut self, pcm: &[f32]) -> Result<()> {
        for frame in pcm.chunks(FRAME) {
            let (tx, rx) = mpsc::channel();
            self.worker
                .send(Request::Push(self.id.unwrap(), frame.to_vec(), tx))?;
            self.output.append(rx.recv().map_err(|_| stopped())??);
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Delta> {
        let (tx, rx) = mpsc::channel();
        self.worker
            .send(Request::Close(self.id.take().unwrap(), Some(tx)))?;
        self.output.append(rx.recv().map_err(|_| stopped())?);
        Ok(std::mem::take(&mut self.output))
    }
}

#[derive(Default)]
pub(crate) struct Delta {
    pub text: String,
    pub frames: Option<ProsodyFrames>,
}

impl Delta {
    fn append(&mut self, other: Self) {
        self.text += &other.text;
        if let Some(pf) = other.frames.filter(|p| p.count > 0) {
            if let Some(frames) = &mut self.frames {
                frames.frames.extend(pf.frames);
                frames.count += pf.count;
            } else {
                self.frames = Some(pf);
            }
        }
    }
}

trait Model {
    fn listen(&self, prosody: bool) -> impl Decode + '_;
}

trait Decode {
    fn push(&mut self, pcm: &[f32]) -> Result<Delta>;
    fn finish(self) -> Delta;
}

struct Decoder<'a> {
    ears: &'a Ears,
    listening: Listening<'a>,
    prosody: bool,
}

impl Model for Ears {
    fn listen(&self, prosody: bool) -> impl Decode + '_ {
        Decoder {
            ears: self,
            listening: open(self, prosody),
            prosody,
        }
    }
}

fn open(ears: &Ears, prosody: bool) -> Listening<'_> {
    if prosody {
        ears.listen_with_prosody(DELAY_MS)
    } else {
        ears.listen(DELAY_MS)
    }
}

fn flush(stream: Listening<'_>, prosody: bool) -> Delta {
    if prosody {
        let (text, frames) = stream.finish_with_prosody();
        Delta {
            text,
            frames: Some(frames),
        }
    } else {
        Delta {
            text: stream.finish(),
            frames: None,
        }
    }
}

impl Decode for Decoder<'_> {
    fn push(&mut self, mut pcm: &[f32]) -> Result<Delta> {
        let mut out = Delta::default();
        while !pcm.is_empty() {
            ensure!(
                !self.listening.is_finished(),
                "Voxtral ended before the utterance's remaining audio"
            );
            if self.listening.is_full() {
                let full = std::mem::replace(&mut self.listening, open(self.ears, self.prosody));
                out.append(flush(full, self.prosody));
            }
            let (now, rest) = pcm.split_at(pcm.len().min(self.listening.room()));
            out.append(Delta {
                text: self.listening.push(now),
                frames: self
                    .prosody
                    .then(|| self.listening.drain_prosody_with_rms().0),
            });
            pcm = rest;
        }
        Ok(out)
    }

    fn finish(self) -> Delta {
        flush(self.listening, self.prosody)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::hear::room::campplus_room::RoomTranscribe;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    struct Mock(Arc<AtomicUsize>);
    impl Drop for Mock {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    pub(crate) fn mock_worker() -> Worker {
        Worker::spawn(|| Ok(Mock(Arc::default()))).unwrap()
    }

    struct Utterance {
        prosody: bool,
        count: usize,
    }

    impl Model for Mock {
        fn listen(&self, prosody: bool) -> impl Decode + '_ {
            Utterance { prosody, count: 0 }
        }
    }

    impl Decode for Utterance {
        fn push(&mut self, pcm: &[f32]) -> Result<Delta> {
            assert!(pcm.len() <= FRAME);
            self.count += pcm.len();
            Ok(Delta {
                text: format!("{}", pcm[0]),
                frames: self.prosody.then(|| ProsodyFrames {
                    frames: vec![pcm[0], 0., 0., 0.],
                    count: 1,
                    dim: 4,
                }),
            })
        }
        fn finish(self) -> Delta {
            Delta {
                text: format!("/{}", self.count),
                frames: None,
            }
        }
    }

    #[test]
    fn concurrent_listeners_share_one_load_and_finish_independently() {
        let loads = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let shared = SharedEars::default();
        let start = Barrier::new(2);
        let acquire = || {
            let drops = drops.clone();
            let loads = loads.clone();
            start.wait();
            shared
                .start(move || {
                    loads.fetch_add(1, Ordering::SeqCst);
                    Ok(Mock(drops))
                })
                .unwrap()
        };
        let (discord, room) = thread::scope(|scope| {
            let discord = scope.spawn(acquire);
            let room = acquire();
            (discord.join().unwrap(), room)
        });
        drop(shared);
        assert_eq!(loads.load(Ordering::SeqCst), 1);
        let mut first = discord.listen(false).unwrap();
        first.push(&[1.; 320]).unwrap();
        let mut stale = discord.listen(true).unwrap();
        stale.push(&[9.]).unwrap();
        drop(stale);
        let second = thread::spawn(move || {
            let (words, frames) = room.transcribe_room(&[2.; FRAME + 1], true).unwrap();
            assert_eq!(words, "22/1281");
            assert_eq!(frames.unwrap().frames, [2., 0., 0., 0., 2., 0., 0., 0.]);
            room
        })
        .join()
        .unwrap();
        assert_eq!(first.output.text, "1");
        first.push(&[3.; 320]).unwrap();
        let finished = first.finish().unwrap();
        assert_eq!(finished.text, "13/640");
        assert!(finished.frames.is_none());
        drop(discord);
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        assert_eq!(
            second.transcribe_room(&[4.], false).unwrap(),
            ("4/1".into(), None)
        );
        drop(second);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_load_is_shared_and_never_reported_ready() {
        let shared = SharedEars::default();
        for n in 0..2 {
            let result = shared.start(move || -> Result<Mock> {
                assert_eq!(n, 0);
                anyhow::bail!("no weights")
            });
            assert_eq!(result.err().unwrap().to_string(), "no weights");
        }
    }
}

#[cfg(test)]
mod gpu {
    use super::*;
    use std::{env, path::Path};

    /// Supply an isolated NVFP4 Models pile and two distinct, short 16 kHz
    /// mono PCM16 fixtures with their expected transcripts. Never log audio/text.
    #[test]
    #[ignore = "requires an admitted CUDA device and isolated Voxtral fixtures"]
    fn interleaved_voxtral() -> Result<()> {
        fn words(s: &str) -> Vec<String> {
            s.split_whitespace()
                .map(|w| {
                    w.chars()
                        .filter(|c| c.is_alphanumeric())
                        .collect::<String>()
                        .to_lowercase()
                })
                .filter(|w| !w.is_empty())
                .collect()
        }
        fn fixture(name: &str) -> Result<(Vec<f32>, Vec<String>)> {
            let path = env::var(format!("{name}_WAV"))?;
            let (pcm, rate) = mary::models::f5::wav::read_pcm16_mono(Path::new(&path));
            let expected = words(&std::fs::read_to_string(env::var(format!(
                "{name}_EXPECT"
            ))?)?);
            ensure!(rate == 16000 && (32000..=240000).contains(&pcm.len()) && !expected.is_empty());
            Ok((pcm, expected))
        }
        fn footprint(phase: &str) -> Result<()> {
            let status = std::fs::read_to_string("/proc/self/status")?;
            let rss = status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .context("RSS")?;
            let gpu = std::process::Command::new("nvidia-smi")
                .args([
                    "--query-compute-apps=pid,used_memory",
                    "--format=csv,noheader,nounits",
                ])
                .output()?;
            ensure!(gpu.status.success());
            let pid = std::process::id().to_string();
            let stdout = String::from_utf8(gpu.stdout)?;
            let mib = stdout
                .lines()
                .filter_map(|line| line.split_once(','))
                .find(|(p, _)| p.trim() == pid)
                .context("CUDA process")?
                .1
                .trim()
                .parse::<usize>()?;
            eprintln!("{phase} {rss} CUDA {mib} MiB");
            Ok(())
        }
        let (a, expect_a) = fixture("CALL")?;
        let (b, expect_b) = fixture("ROOM")?;
        ensure!(expect_a != expect_b);
        let shared = SharedEars::default();
        let worker = shared.start(|| {
            let path = env::var("MARY_VOXTRAL_NATIVE_PILE")?;
            let handle = mary::model_collection::parse_collection_handle(&env::var(
                "MARY_MODELS_COLLECTION",
            )?)?;
            let models = crate::model_storage::models_in(Path::new(&path), handle)?;
            Ears::load(&models, Default::default())
        })?;
        footprint("loaded")?;
        let peer = shared.start(|| -> Result<Ears> { anyhow::bail!("second load") })?;
        let mut call = worker.listen(false)?;
        let mut room = peer.listen(true)?;
        call.push(&a[..16000])?;
        room.push(&b[..16000])?;
        footprint("both streams")?;
        call.push(&a[16000..])?;
        let first = call.finish()?;
        ensure!(
            first.frames.is_none() && words(&first.text) == expect_a,
            "call transcript"
        );
        drop(worker);
        room.push(&b[16000..])?;
        let second = room.finish()?;
        ensure!(words(&second.text) == expect_b, "room transcript");
        let pf = second.frames.context("room prosody")?;
        ensure!(!pf.frames.is_empty() && pf.frames.iter().all(|v| v.is_finite()));
        footprint("finished")?;
        Ok(())
    }
}
