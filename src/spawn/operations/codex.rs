//! The node owns delivery. This feeder owns one app-server connection and
//! its input; only the node's rollout reader can accept an offer.
use super::*;
use crate::spawn::{
    codex_feed as rpc,
    handoff::{Handoff, OfferState},
};

struct Pending {
    id: String,
    delivery: Id,
    steered: Option<String>,
    rejected: bool,
}

impl Spawn {
    pub(super) fn feed_claimed_codex(
        &self,
        request: &FeedRequest,
        out: &mut dyn std::io::Write,
        stop: Option<&std::sync::atomic::AtomicBool>,
        mut observe: Option<&mut ConversationObserver<'_>>,
    ) -> Result<FeedEnd> {
        ensure!(
            request.claimed,
            "Codex app-server needs claimed node delivery"
        );
        ensure!(
            (1..=100).contains(&request.context_percent),
            "invalid context share"
        );
        let prompt = std::fs::read_to_string(self.launch.file(&request.name, "prompt"))?;
        let stopping = || stop.is_some_and(|stop| stop.load(std::sync::atomic::Ordering::SeqCst));
        let sleep_interval = || {
            let until = std::time::Instant::now() + request.interval;
            while std::time::Instant::now() < until {
                if stopping() {
                    break;
                }
                std::thread::sleep(
                    until
                        .saturating_duration_since(std::time::Instant::now())
                        .min(Duration::from_millis(100)),
                );
            }
        };
        let mut round = 0u64;
        let mut warned_incomplete = false;
        let (cwd, effort, model, started) = loop {
            if stopping() {
                return Ok(FeedEnd::Stopped);
            }
            let startup = (|| -> Result<_> {
                let view = self.show(&request.name)?;
                let run = view
                    .runs
                    .iter()
                    .find(|run| run.id == request.run)
                    .context("no recorded Codex run")?;
                let [cwd] = run.workdir.as_slice() else {
                    bail!("Codex run has no unique workdir");
                };
                let [effort] = run.effort.as_slice() else {
                    bail!("Codex run has no unique effort");
                };
                ensure!(run.model.len() <= 1, "Codex run has conflicting models");
                let model = run.model.first().cloned();
                let (started, _, _) = self
                    .run_started(request.run)?
                    .context("Codex run has not started")?;
                Ok((cwd.clone(), effort.clone(), model, started))
            })();
            match startup {
                Ok(values) => break values,
                Err(error)
                    if error
                        .chain()
                        .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()) =>
                {
                    if !warned_incomplete {
                        eprintln!(
                            "zooid feed {}: waiting for complete Spawn index before Codex startup: {error:#}",
                            request.name
                        );
                        warned_incomplete = true;
                    }
                    round += 1;
                    if request.rounds.is_some_and(|limit| round >= limit) {
                        return Ok(FeedEnd::Rounds);
                    }
                    sleep_interval();
                }
                Err(error) => return Err(error),
            }
        };
        let cwd = cwd.as_str();
        let effort = effort.as_str();
        let model = model.as_deref();
        let handoff = Handoff::new(&self.launch.state_dir, &request.name);
        handoff.open(request.run, 0)?;
        // Every exit fences custody, including protocol/read/write errors.
        let result = (|| {
            let path = self.launch.file(&request.name, "report");
            let mut reader = rpc::ReportReader::new(path.clone());
            let mut init = Some(InitReader::new(path, Provider::Codex));
            let mut setup = 0;
            let mut pending: Option<Pending> = None;
            let mut written_at = 0;
            rpc::write(out, &rpc::initialize())?;
            let mut despawn_watch = crate::storage::ScopeWatch::default();
            loop {
                if stop.is_some_and(|stop| stop.load(std::sync::atomic::Ordering::SeqCst)) {
                    return Ok(FeedEnd::Stopped);
                }
                match self.despawned_since_watched(&request.name, started, &mut despawn_watch) {
                    Ok(Some(_)) => return Ok(FeedEnd::Despawned),
                    Ok(None) => {}
                    Err(error) => eprintln!(
                        "zooid feed {}: reading despawn failed: {error:#}",
                        request.name
                    ),
                }
                reader.advance()?;
                for response in std::mem::take(&mut reader.responses) {
                    let id = response["id"].as_str().unwrap_or_default();
                    if let Some(waiting) = pending.as_mut().filter(|waiting| waiting.id == id) {
                        if let Some(error) = response.get("error") {
                            if waiting.steered.is_some() && rpc::stale_steer(error) {
                                waiting.rejected = true;
                            } else {
                                bail!("Codex delivery RPC {id} failed: {error}");
                            }
                        } else {
                            pending = None;
                        }
                    } else if (setup == 0 && id == rpc::INITIALIZE)
                        || (setup == 1 && id == rpc::THREAD_START)
                    {
                        if let Some(error) = response.get("error") {
                            bail!("Codex setup {id} failed: {error}");
                        }
                        if setup == 0 {
                            rpc::write(out, &rpc::initialized())?;
                            rpc::write(
                                out,
                                &rpc::thread_start(
                                    Path::new(cwd),
                                    model,
                                    self.launch.codex_context_window,
                                ),
                            )?;
                            setup = 1;
                        } else {
                            let thread = reader
                                .turns
                                .thread_id
                                .as_deref()
                                .context("thread/start has no thread")?;
                            written_at = reader.position();
                            rpc::write(
                                out,
                                &rpc::turn_start(rpc::WAKE, thread, &prompt, effort, rpc::WAKE),
                            )?;
                            setup = 2;
                        }
                    } else if id == rpc::WAKE && response.get("error").is_some() {
                        bail!("Codex wake failed: {}", response["error"]);
                    }
                }
                if let (Some(init_reader), Some(observer)) = (init.as_mut(), observe.as_deref_mut())
                {
                    if self.observe_init(request, &handoff, init_reader, None, observer) {
                        init = None;
                    }
                }
                if setup == 2 {
                    let turns = reader.turns.clone();
                    let idle = turns.idle_since(written_at);
                    handoff.stopped(request.run, idle)?;
                    // A refused steer has handed nothing off. Only after the
                    // exact old turn completes, and independent rollout evidence
                    // is absent, can the same offer return to Prepared.
                    if let Some(waiting) = pending.as_ref().filter(|waiting| {
                        waiting.rejected
                            && waiting.steered == turns.last_completed
                            && turns.turn_id.is_none()
                    }) {
                        handoff.retry_rejected(request.run, waiting.delivery, |offer| {
                            crate::spawn::handoff::codex_turn(
                                &self.launch.state_dir,
                                &request.name,
                                offer,
                            )
                        })?;
                        pending = None;
                    }
                    if pending.is_none() && idle && turns.failed() {
                        // Record the failed turn before closing input. A missing
                        // signing key must not turn its process exit into success.
                        match self.publish(entity! { ExclusiveId::force_ref(&request.run) @
                            metadata::tag: TAG_TASK_UNFINISHED_RUN,
                        }) {
                            Ok(()) => return Ok(FeedEnd::TurnFailed),
                            Err(error) => eprintln!(
                                "zooid feed {}: recording failed turn: {error:#}; input stays open",
                                request.name
                            ),
                        }
                    } else if pending.is_none() && idle && turns.over(request.context_percent) {
                        match self.record_context_end(
                            request.run,
                            turns.compacted,
                            turns.occupancy,
                            turns.window,
                            request.context_percent,
                        ) {
                            Ok(()) => return Ok(FeedEnd::ContextOver),
                            Err(error) => eprintln!(
                                "zooid feed {}: recording context end: {error:#}; input stays open",
                                request.name
                            ),
                        }
                    } else if pending.is_none() && (idle || turns.turn_id.is_some()) {
                        if let Some((offer, from)) = handoff
                            .offer()?
                            .filter(|offer| {
                                offer.run == request.run
                                    && offer.state == OfferState::Prepared
                                    && Some(offer.conversation.as_str())
                                        == turns.thread_id.as_deref()
                            })
                            .and_then(|offer| {
                                // A missing/unreadable rollout is not byte zero.
                                // Keep the offer prepared until its boundary is known.
                                let path = rpc::rollout_file(
                                    &self.launch.state_dir,
                                    &request.name,
                                    request.run,
                                    &offer.conversation,
                                )?;
                                let from = std::fs::metadata(path).ok()?.len();
                                Some((offer, from))
                            })
                        {
                            let thread = turns.thread_id.as_deref().unwrap();
                            let client_id = format!("{:x}", offer.delivery);
                            let id =
                                format!("{}-{}", client_id, if idle { "start" } else { "steer" });
                            let at = reader.position();
                            let mut write = |text: &str| {
                                rpc::write_stdin(
                                    out,
                                    &match turns.turn_id.as_deref() {
                                        Some(turn) => {
                                            rpc::turn_steer(&id, thread, turn, text, &client_id)
                                        }
                                        None => {
                                            rpc::turn_start(&id, thread, text, effort, &client_id)
                                        }
                                    },
                                )
                            };
                            let handed = if idle {
                                handoff.hand_off_stdin_from(request.run, from, &mut write)?
                            } else {
                                handoff.steer_stdin_from(request.run, from, &mut write)?
                            };
                            if handed {
                                written_at = at;
                                pending = Some(Pending {
                                    id,
                                    delivery: offer.delivery,
                                    steered: turns.turn_id,
                                    rejected: false,
                                });
                            }
                        }
                    }
                }
                round += 1;
                if request.rounds.is_some_and(|limit| round >= limit) {
                    return Ok(FeedEnd::Rounds);
                }
                let until = std::time::Instant::now() + request.interval;
                while std::time::Instant::now() < until {
                    if stop.is_some_and(|stop| stop.load(std::sync::atomic::Ordering::SeqCst)) {
                        break;
                    }
                    std::thread::sleep(
                        until
                            .saturating_duration_since(std::time::Instant::now())
                            .min(Duration::from_millis(100)),
                    );
                }
            }
        })();
        handoff.close(request.run)?;
        result
    }
}
