//! The room speaker: say requests for a room ([`crate::schemas::discord::say_place`]),
//! spoken through that room's body with the owner's one speech worker.
//!
//! A room is a shared address in its workspace: one room speaker per
//! (workspace, room). Two owners reading one workspace that both configure
//! `living-room` would both speak what is asked of it, so different audiences
//! need distinct names. The room names the place, not a body: the owner's
//! configuration says which body serves it when a request plays.
//!
//! Requests play oldest first, like a voice channel's ([`super::say`]). One
//! whose turn comes more than [`SAY_STALE`] after it was asked is failed, not
//! played: that is checked when its turn comes, against the clock, not only
//! when the speaker started, so a request that waited in a long queue (or for
//! a body that was away) is not spoken into a conversation that moved on.

use super::say::SayQueue;
use crate::discord::{interval_key, moment, SayOutcome, SAY_STALE};
use anyhow::Result;
use soma_client::speaker::SpeakReceipt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use triblespace::prelude::inlineencodings::NsTAIInterval;
use triblespace::prelude::*;

/// What a room speaks through: its body's speaker. The owner implements it
/// over the organ connection (`speak-live`, `OrganIntake::speak` with the
/// room's configured body); the tests use a stand-in.
pub trait RoomBody: Send + Sync + 'static {
    /// Play `pcm` (24 kHz mono, in order, ended when its sender is dropped)
    /// and answer once it drained or could not play. Dropping the returned
    /// future cuts the speech.
    fn speak(
        &self,
        pcm: tokio::sync::mpsc::Receiver<Vec<i16>>,
    ) -> Pin<Box<dyn Future<Output = Result<SpeakReceipt>> + Send>>;
}

/// A room and the body that speaks for it, for [`super::live::Live::room`].
/// `requests` is the store of the room's own workspace, where its say
/// requests are asked and settled: only the speech worker is shared with the
/// voice channel, never its queue, so a say to a room in one workspace is
/// never spoken by a same-named room of another.
#[derive(Clone)]
pub struct RoomSpeaker {
    pub room: String,
    pub body: Arc<dyn RoomBody>,
    pub requests: crate::discord::Discord,
}

/// Whether a request asked at `requested_at` is too old to play `now`.
pub fn stale_at(requested_at: Inline<NsTAIInterval>, now: Inline<NsTAIInterval>) -> bool {
    interval_key(now) - interval_key(requested_at) > SAY_STALE.as_nanos() as i128
}

/// Start `room`'s speaker with `speech`, the voice channel's worker. The
/// queue is made from the room alone (its own store, its own name): nothing of
/// the voice channel but the worker reaches it.
#[cfg(feature = "discord-voice")]
pub(crate) fn start(
    room: RoomSpeaker,
    speech: crate::voice::worker::SpeechWorker,
    started: Inline<NsTAIInterval>,
) -> tokio::task::JoinHandle<Result<()>> {
    let requests = SayQueue::at(
        room.requests,
        crate::discord::SayPlace::Room(room.room),
        started,
    );
    tokio::spawn(speak_room(speech, requests, room.body, crate::clock::now))
}

/// How often the room speaker looks for new requests, as a channel's does.
#[cfg(feature = "discord-voice")]
const QUEUE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Speak the requests of `requests`' room through `body`, with `speech`,
/// until the synthesizer breaks (then the error) or the task is dropped.
#[cfg(feature = "discord-voice")]
pub(crate) async fn speak_room(
    speech: crate::voice::worker::SpeechWorker,
    mut requests: SayQueue,
    body: Arc<dyn RoomBody>,
    clock: fn() -> Result<hifitime::Epoch>,
) -> Result<()> {
    use crate::voice::worker::{QueuedSpeech, Unspoken};
    speech.ready().await?;
    loop {
        let (queue, next) = blocking(move || {
            let next = requests.next();
            Ok((requests, next))
        })
        .await?;
        requests = queue;
        let say = match next {
            Ok(Some(say)) => say,
            Ok(None) => {
                tokio::time::sleep(QUEUE_POLL).await;
                continue;
            }
            Err(error) => {
                eprintln!("[room] reading the say requests failed: {error:#}");
                tokio::time::sleep(QUEUE_POLL).await;
                continue;
            }
        };
        let request = say.request;
        let asked = say.requested_at;
        let stale = || -> Result<bool> { Ok(stale_at(asked, moment(clock()?))) };
        let outcome = if stale()? {
            Err(format!(
                "its turn came more than {} s after it was asked",
                SAY_STALE.as_secs()
            ))
        } else {
            record(&requests, request, SayOutcome::Started).await;
            let line = QueuedSpeech {
                text: say.text,
                options: say.options,
            };
            match speak_line(&speech, &*body, line, &stale).await {
                Ok(None) => Err(format!(
                    "its first audio came more than {} s after it was asked",
                    SAY_STALE.as_secs()
                )),
                Ok(Some(receipt)) if receipt.status == "played" => Ok(()),
                Ok(Some(receipt)) => Err(format!(
                    "the body answered {}{}",
                    receipt.status,
                    receipt
                        .reason
                        .map(|reason| format!(": {reason}"))
                        .unwrap_or_default()
                )),
                Err(Unspoken::Line(error)) => Err(format!("{error:#}")),
                Err(Unspoken::Synthesizer(error)) => {
                    let reason = format!("the synthesizer broke: {error:#}");
                    record(&requests, request, SayOutcome::Failed(&reason)).await;
                    return Err(error.context("the synthesizer broke"));
                }
            }
        };
        match outcome {
            Ok(()) => record(&requests, request, SayOutcome::Played).await,
            Err(reason) => {
                eprintln!("[room] say request {request:X} failed: {reason}");
                record(&requests, request, SayOutcome::Failed(&reason)).await;
            }
        }
    }
}

/// Speak one line through `body`: its pieces are synthesized in order, the
/// next asked for while one streams, and their PCM streamed as it is decoded.
/// The body is asked to speak only once the first audio is there, and not at
/// all if the line went `stale` waiting for it (`None`): the one worker may be
/// busy with another place's lines. A body that cannot play answers at once
/// and nothing more is synthesized; a synthesis that fails cuts what was
/// streamed of the line.
#[cfg(feature = "discord-voice")]
async fn speak_line(
    speech: &crate::voice::worker::SpeechWorker,
    body: &dyn RoomBody,
    line: crate::voice::worker::QueuedSpeech,
    stale: &(dyn Fn() -> Result<bool> + Sync),
) -> Result<Option<SpeakReceipt>, crate::voice::worker::Unspoken> {
    use crate::voice::worker::Unspoken;
    line.validate().map_err(Unspoken::Line)?;
    let pieces = line.pieces();
    let Some(first_piece) = pieces.first() else {
        return Err(Unspoken::Line(anyhow::anyhow!(
            "a line to say must not be empty"
        )));
    };
    let mut synthesis = speech.request(first_piece.clone());
    let Some(first) = synthesis.next().await? else {
        return Err(Unspoken::Line(anyhow::anyhow!(
            "synthesis returned no audio"
        )));
    };
    if stale().map_err(Unspoken::Line)? {
        return Ok(None);
    }
    let (pcm, stream) = tokio::sync::mpsc::channel::<Vec<i16>>(8);
    let to_pcm = |chunk: Vec<f32>| -> Vec<i16> {
        chunk
            .iter()
            .map(|sample| (sample.clamp(-1.0, 1.0) * 32_767.0) as i16)
            .collect()
    };
    let feeding = async move {
        if pcm.send(to_pcm(first)).await.is_err() {
            return Ok(());
        }
        let mut next = pieces.get(1).map(|piece| speech.request(piece.clone()));
        let mut index = 0;
        loop {
            while let Some(chunk) = synthesis.next().await? {
                if pcm.send(to_pcm(chunk)).await.is_err() {
                    // The body stopped listening; its receipt says why.
                    return Ok(());
                }
            }
            index += 1;
            let Some(following) = next.take() else {
                return Ok(());
            };
            synthesis = following;
            next = pieces
                .get(index + 1)
                .map(|piece| speech.request(piece.clone()));
        }
    };
    let speaking = body.speak(stream);
    tokio::pin!(feeding, speaking);
    tokio::select! {
        fed = &mut feeding => {
            fed?;
            speaking.await.map(Some).map_err(Unspoken::Line)
        }
        answered = &mut speaking => answered.map(Some).map_err(Unspoken::Line),
    }
}

#[cfg(feature = "discord-voice")]
async fn record(requests: &SayQueue, request: Id, outcome: SayOutcome<'_>) {
    let recorder = requests.clone();
    let reason = match outcome {
        SayOutcome::Failed(reason) => Some(reason.to_owned()),
        _ => None,
    };
    let started = matches!(outcome, SayOutcome::Started);
    let recorded = blocking(move || {
        let outcome = match (&reason, started) {
            (Some(reason), _) => SayOutcome::Failed(reason),
            (None, true) => SayOutcome::Started,
            (None, false) => SayOutcome::Played,
        };
        recorder.record(request, outcome).map(drop)
    })
    .await;
    if let Err(error) = recorded {
        eprintln!("[room] say request {request:X} was not recorded: {error:#}");
    }
}

#[cfg(feature = "discord-voice")]
async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| anyhow::anyhow!("a store task stopped: {error}"))?
}

#[cfg(all(test, feature = "discord-voice"))]
mod tests {
    use super::*;
    use crate::discord::{Discord, SayPlace};
    use crate::voice::options::SpeechOptions;
    use crate::voice::worker::{SpeechWorker, Utterance, Voicing};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Duration;

    /// A voice that says every line as three hops of 480 samples.
    struct Tone;
    struct Hops(Vec<Vec<f32>>);
    impl Utterance for Hops {
        fn next_chunk(&mut self) -> Option<Vec<f32>> {
            (!self.0.is_empty()).then(|| self.0.remove(0))
        }
        fn finish(self) -> Result<()> {
            Ok(())
        }
    }
    impl Voicing for Tone {
        type Utterance = Hops;
        fn prime(&self) -> Result<()> {
            Ok(())
        }
        fn start(&self, _text: &str, _options: &SpeechOptions) -> Result<(f32, Hops)> {
            Ok((0.06, Hops(vec![vec![0.5; 480]; 3])))
        }
    }

    /// A body that answers as Soma does: `played` after reading all of the
    /// speech, or `busy` at once. It keeps how many samples each speech had.
    struct Body {
        heard: Arc<Mutex<Vec<usize>>>,
        answer: &'static str,
    }
    impl RoomBody for Body {
        fn speak(
            &self,
            mut pcm: tokio::sync::mpsc::Receiver<Vec<i16>>,
        ) -> Pin<Box<dyn Future<Output = Result<SpeakReceipt>> + Send>> {
            let heard = self.heard.clone();
            let answer = self.answer;
            Box::pin(async move {
                let mut samples = 0;
                if answer == "played" {
                    while let Some(chunk) = pcm.recv().await {
                        samples += chunk.len();
                    }
                }
                heard.lock().unwrap().push(samples);
                Ok(SpeakReceipt {
                    status: answer.into(),
                    samples: samples as u64,
                    underrun_samples: 0,
                    reason: None,
                })
            })
        }
    }

    struct Scratch {
        _directory: tempfile::TempDir,
        pile: PathBuf,
        key: PathBuf,
    }

    impl Scratch {
        fn new() -> Self {
            crate::test_support::clear_ambient_environment();
            let directory = tempfile::tempdir().unwrap();
            let pile = directory.path().join("room.pile");
            let key = directory.path().join("room.key");
            std::fs::File::create(&pile).unwrap();
            crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
            Self {
                _directory: directory,
                pile,
                key,
            }
        }

        fn asker(&self) -> Discord {
            Discord::new(self.pile.clone(), Some(self.key.clone()))
        }

        fn queue(&self, place: SayPlace, started: Inline<NsTAIInterval>) -> SayQueue {
            let storage =
                crate::storage::Storage::shared(self.pile.clone(), Some(self.key.clone()));
            SayQueue::at(Discord::with_storage(storage), place, started)
        }

        fn say(&self, place: &SayPlace, text: &str) -> Id {
            self.asker()
                .request_speech(place, text, &SpeechOptions::default(), Some("ada"))
                .unwrap()
        }

        fn unsettled(&self, place: &SayPlace) -> usize {
            self.asker().unsettled_speech(place).unwrap().len()
        }

        /// While a speaker writes, another store's read can meet a
        /// foundation it cannot read yet: that is "not settled yet".
        fn settled(&self, place: &SayPlace) -> bool {
            self.asker()
                .unsettled_speech(place)
                .is_ok_and(|pending| pending.is_empty())
        }

        /// What `discord live` uses: one store for the life of the process.
        fn speaker_store(&self) -> Discord {
            Discord::with_storage(crate::storage::Storage::shared(
                self.pile.clone(),
                Some(self.key.clone()),
            ))
        }
    }

    fn room() -> SayPlace {
        SayPlace::Room("living-room".to_owned())
    }

    fn now() -> Inline<NsTAIInterval> {
        moment(crate::clock::now().unwrap())
    }

    /// A store call from an async test: the store blocks on a runtime of its
    /// own, so it runs where blocking is allowed, as the speaker's do.
    async fn store<T: Send + 'static>(
        scratch: &Arc<Scratch>,
        call: impl FnOnce(&Scratch) -> T + Send + 'static,
    ) -> T {
        let scratch = scratch.clone();
        tokio::task::spawn_blocking(move || call(&scratch))
            .await
            .unwrap()
    }

    /// Run `room`'s speaker from `scratch` until `done` says so or ten
    /// seconds pass; what the body heard.
    async fn speak_until(
        scratch: &Arc<Scratch>,
        room: RoomSpeaker,
        heard: Arc<Mutex<Vec<usize>>>,
        done: fn(&Scratch) -> bool,
    ) -> Vec<usize> {
        let speaker = start(room, SpeechWorker::spawn(|| Tone), now());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !store(scratch, done).await && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        speaker.abort();
        let heard = heard.lock().unwrap().clone();
        heard
    }

    fn speaker(scratch: &Scratch, answer: &'static str) -> (RoomSpeaker, Arc<Mutex<Vec<usize>>>) {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let body = Arc::new(Body {
            heard: heard.clone(),
            answer,
        });
        let room = RoomSpeaker {
            room: "living-room".to_owned(),
            body,
            requests: scratch.speaker_store(),
        };
        (room, heard)
    }

    /// A room's request is synthesized and streamed to the room's body, and
    /// settles once the body answered; the voice channel's is not touched.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_room_request_is_spoken_through_the_body_and_settled() {
        let scratch = Arc::new(Scratch::new());
        store(&scratch, |s| {
            s.say(&room(), "Tea is ready.");
            s.say(
                &SayPlace::channel("200000000000000201"),
                "Only in the call.",
            );
        })
        .await;
        let (room_speaker, heard) = speaker(&scratch, "played");
        let heard = speak_until(&scratch, room_speaker, heard, |s| s.settled(&room())).await;
        assert_eq!(heard, [3 * 480], "three hops, once");
        let (in_room, in_channel) = store(&scratch, |s| {
            (
                s.unsettled(&room()),
                s.unsettled(&SayPlace::channel("200000000000000201")),
            )
        })
        .await;
        assert_eq!(in_room, 0);
        assert_eq!(in_channel, 1, "not the room's to speak");
    }

    /// A body that cannot play answers at once: the request is settled as
    /// failed (it was never read to its end), not left to play again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_busy_body_fails_the_request() {
        let scratch = Arc::new(Scratch::new());
        store(&scratch, |s| {
            s.say(&room(), "Are you there?");
        })
        .await;
        let (room_speaker, heard) = speaker(&scratch, "busy");
        let heard = speak_until(&scratch, room_speaker, heard, |s| s.settled(&room())).await;
        assert_eq!(heard, [0], "asked once, and it said busy");
        assert_eq!(store(&scratch, |s| s.unsettled(&room())).await, 0);
    }

    /// A speaker that is already running (so the request is not stale at its
    /// start) and whose clock reads 121 s after the request was asked when its
    /// turn comes fails it without asking the body (Astra, 82065a08).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_whose_turn_comes_too_late_is_failed_unspoken() {
        let scratch = Arc::new(Scratch::new());
        store(&scratch, |s| {
            s.say(&room(), "Good morning.");
        })
        .await;
        fn late() -> Result<hifitime::Epoch> {
            Ok(crate::clock::now()? + hifitime::Duration::from_seconds(121.0))
        }
        let heard = Arc::new(Mutex::new(Vec::new()));
        let body = Arc::new(Body {
            heard: heard.clone(),
            answer: "played",
        });
        let requests = store(&scratch, |s| s.queue(room(), now())).await;
        let speaker = tokio::spawn(speak_room(
            SpeechWorker::spawn(|| Tone),
            requests,
            body,
            late,
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !store(&scratch, |s| s.settled(&room())).await
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        speaker.abort();
        assert!(heard.lock().unwrap().is_empty(), "the body was never asked");
        assert_eq!(store(&scratch, |s| s.unsettled(&room())).await, 0);
    }

    /// The room speaks only the requests of its own store (its workspace):
    /// a room of the same name in another workspace is someone else's, and its
    /// request is neither spoken nor settled here. Through the same start the
    /// voice channel's session uses, which makes the queue from the room alone
    /// (Astra, 82065a08 notes fd9c59c5, and the one after).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_room_speaks_only_its_own_workspaces_requests() {
        let private = Arc::new(Scratch::new());
        let office = Arc::new(Scratch::new());
        let desk = || SayPlace::Room("desk".to_owned());
        store(&private, move |s| {
            s.say(&desk(), "Only for the private desk.");
        })
        .await;
        store(&office, move |s| {
            s.say(&desk(), "For the office desk.");
        })
        .await;
        let (mut room_speaker, heard) = speaker(&office, "played");
        room_speaker.room = "desk".to_owned();
        let heard = speak_until(&office, room_speaker, heard, |s| {
            s.settled(&SayPlace::Room("desk".to_owned()))
        })
        .await;
        assert_eq!(heard, [3 * 480], "the office's line, once");
        let private_left = store(&private, move |s| s.unsettled(&desk())).await;
        assert_eq!(private_left, 1, "the private desk's is not ours");
    }

    #[test]
    fn stale_is_measured_from_when_it_was_asked() {
        let asked = moment(hifitime::Epoch::from_unix_seconds(1_800_000_000.0));
        let after = |seconds: f64| {
            moment(hifitime::Epoch::from_unix_seconds(
                1_800_000_000.0 + seconds,
            ))
        };
        assert!(!stale_at(asked, after(120.0)));
        assert!(stale_at(asked, after(121.0)));
    }
}
