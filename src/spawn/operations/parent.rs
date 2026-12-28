//! Node-owned launches, contract v0 (goal fd6af1f2; CC 7fc5dcb6, Astra's
//! rules on goal 63c5ff1d). The running node is the parent of each context it
//! launches: it commits the run before any process exists
//! ([`Spawn::commit`]), spawns the process itself from the [`ChildSpec`] the
//! commit returns, holds the process's input and drives the claimed feeder on
//! it ([`ChildSpec::feed_request`], [`Spawn::feed_until`]), reaps it, and finishes
//! it by its run ([`Spawn::finish`]). A successor that is due comes back from
//! the finish as a [`LaunchRequest`] for the same parent to commit and start;
//! nothing here starts a waiter or a unit.
//!
//! [`SystemdLauncher`] stays the transitional implementation of the same
//! contract: a unit is its process's parent, and its stop-post settlement its
//! finish. The child's script is still the unit script (bash as the exec
//! wrapper for its environment and secrets), marked transitional with it.

use super::super::handoff::Handoff;
use super::*;
use std::process::Stdio;

/// The result a run records when its parent could not start its process.
pub const NOT_STARTED_RESULT: &str = "not-started";
/// The result a run records when its parent was lost before it reaped it:
/// the exit is unknown.
pub const LOST_RESULT: &str = "lost";

/// What a node asks to launch.
#[derive(Clone, Debug)]
pub enum LaunchRequest {
    /// A brief's context ([`Spawn::run`]).
    Run(RunRequest),
    /// A declared zooid's context ([`Spawn::realise`]).
    Realise(super::super::RealiseRequest),
    /// The next context after `after`, which this node finished
    /// ([`Finished::next`]).
    Next { name: String, after: Id },
}

/// What a commit did.
#[derive(Debug)]
pub enum Commit {
    /// The run is recorded as this node's, before any process exists: its
    /// [`Launched::child`] is what the node starts.
    Committed(Box<Launched>),
    /// Nothing was written, and why.
    Refused(super::super::Refusal),
    /// A context after the one finished has already started.
    AlreadyStarted(Id),
}

/// The process a node starts for a committed run. Bash is the exec wrapper
/// for the unit script's environment and secrets (transitional, as the
/// script is); the agent is its exec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildSpec {
    pub name: String,
    pub run: Id,
    /// The systemd scope the node runs the child in (`<unit>.scope`), as
    /// the run and [`Launched::unit`] record it, so `zooid wait` reads it.
    pub unit: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub workdir: PathBuf,
    /// The child's stdout and stderr are appended here, as the unit's are.
    pub log: PathBuf,
    /// The node holds the child's input and drives the claimed feeder on it
    /// ([`Self::feed_request`]); otherwise its input is `/dev/null`.
    pub fed: bool,
    /// The agent fed, which its claimed feeder writes for and judges
    /// ([`Self::feed_request`]).
    pub provider: Provider,
    /// How long the node waits for the child once the feeder has closed its
    /// input before it ends the child.
    pub grace: Duration,
    /// The memory cap the unit would have had (`MemoryMax`), for the node
    /// to apply to the child's cgroup.
    pub memory_max: String,
}

impl ChildSpec {
    /// The command that starts the child, its input piped when fed.
    pub fn command(&self) -> Result<Command> {
        let log = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.log)
                .with_context(|| format!("open {}", self.log.display()))
        };
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(&self.workdir)
            .stdin(if self.fed {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(log()?)
            .stderr(log()?);
        Ok(command)
    }

    /// The claimed feeder's request for this child's input.
    pub fn feed_request(&self, interval: Duration) -> FeedRequest {
        FeedRequest {
            name: self.name.clone(),
            run: self.run,
            interval,
            rounds: None,
            claimed: true,
            provider: self.provider,
            context_percent: if self.provider == Provider::Codex {
                super::super::codex_feed::DEFAULT_CONTEXT_PERCENT
            } else {
                super::super::claude_feed::DEFAULT_CONTEXT_PERCENT
            },
        }
    }
}

/// How a node-owned child ended, as its parent knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChildExit {
    /// The parent could not start the process.
    NotStarted { error: String },
    /// Reaped: its exit code, or the signal that ended it.
    Exited {
        code: Option<i32>,
        signal: Option<i32>,
    },
    /// Not reaped: the parent that held it is gone (before or after the
    /// exec). Its exit is unknown; nothing is withdrawn, and its finish
    /// starts nothing. Its node's next placement pass starts its next
    /// context if one is due ([`NextContextCause::Lost`]).
    Lost,
}

impl ChildExit {
    /// The end settlement records: a reaped exit as systemd would report
    /// it, an unknown one with neither code nor signal.
    pub fn exit(&self) -> Exit {
        let unknown = |result: &str| Exit {
            code: None,
            signal: None,
            result: Some(result.to_owned()),
        };
        match self {
            Self::NotStarted { .. } => unknown(NOT_STARTED_RESULT),
            Self::Lost => unknown(LOST_RESULT),
            Self::Exited {
                code: Some(code), ..
            } => Exit {
                code: u64::try_from(*code).ok(),
                signal: None,
                result: Some(if *code == 0 { "success" } else { "exit-code" }.to_owned()),
            },
            Self::Exited {
                code: None,
                signal: Some(signal),
            } => Exit {
                code: None,
                signal: Some(signal_name(*signal)),
                result: Some("signal".to_owned()),
            },
            Self::Exited {
                code: None,
                signal: None,
            } => unknown(LOST_RESULT),
        }
    }

    pub fn from_status(status: std::process::ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt as _;
        Self::Exited {
            code: status.code(),
            signal: status.signal(),
        }
    }
}

/// A signal's name as systemd's `EXIT_STATUS` gives it (`TERM`, `KILL`).
fn signal_name(signal: i32) -> String {
    match signal {
        1 => "HUP",
        2 => "INT",
        3 => "QUIT",
        4 => "ILL",
        6 => "ABRT",
        7 => "BUS",
        8 => "FPE",
        9 => "KILL",
        11 => "SEGV",
        13 => "PIPE",
        14 => "ALRM",
        15 => "TERM",
        _ => return signal.to_string(),
    }
    .to_owned()
}

/// A finished node-owned run.
#[derive(Clone, Debug)]
pub struct Finished {
    pub settled: Settled,
    /// The successor the same parent commits and starts, when one is due.
    pub next: Option<LaunchRequest>,
}

/// A node-owned run on this host with no recorded end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnfinishedRun {
    pub name: String,
    pub run: Id,
}

/// A node-owned run with no recorded end, as the facts hold it.
pub(super) struct ParentedRun {
    pub spawn: Id,
    pub run: Id,
    pub hosts: Vec<HostKey>,
    pub names: Vec<String>,
}

impl Spawn {
    /// Prepare and record a node-owned launch, starting nothing: the run is
    /// published as this node's ([`TAG_PARENT_OWNED_RUN`], with the node's
    /// host) before any process exists, and [`Launched::child`] is what the
    /// node starts. Only a parent-owned configuration commits.
    pub fn commit(&self, request: &LaunchRequest) -> Result<Commit> {
        ensure!(
            self.launch.parent_owned,
            "only a parent-owned launch configuration commits a node-owned run; nothing was \
             written"
        );
        let launched = match request {
            LaunchRequest::Run(run) => self.run(run)?,
            LaunchRequest::Realise(realise) => match self.realise(realise)? {
                super::super::Realised::Started(launched) => *launched,
                super::super::Realised::Refused(refusal) => return Ok(Commit::Refused(refusal)),
            },
            LaunchRequest::Next { name, after } => {
                match self.try_next_context(name, *after, Duration::ZERO, Duration::from_millis(1)) {
                    Ok(NextContext::Started(launched)) => launched,
                    Ok(NextContext::AlreadyStarted(newer)) => {
                        return Ok(Commit::AlreadyStarted(newer));
                    }
                    Err(failure)
                        if failure
                            .error
                            .downcast_ref::<super::super::PendingBeforeWrite>()
                            .is_some()
                            && failure
                                .error
                                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                                .is_some() =>
                    {
                        return Err(failure
                            .error
                            .context(format!("{name}'s next context was not started")));
                    }
                    Err(failure) => {
                        return Err(self.report_next_context_failure(name, *after, failure));
                    }
                }
            }
        };
        ensure!(
            launched.child.is_some(),
            "run {:x} was launched without a child for its node",
            launched.run
        );
        Ok(Commit::Committed(Box::new(launched)))
    }

    /// Finish node-owned run `run` of `name` by how its parent saw it end.
    /// Its custody of the offer sidecar is fenced first, so none of its
    /// producers (its feeder, its hooks) hands anything off afterwards;
    /// then it is settled as its unit's stop-post step would settle it.
    /// A successor is returned only after a reaped exit, when one is due
    /// ([`next_context_due`]); a lost or unstarted child withdraws nothing
    /// and starts nothing here (a lost one's next context, when due, is its
    /// node's next placement pass's). Safe to run again.
    pub fn finish(&self, name: &str, run: Id, exit: ChildExit) -> Result<Finished> {
        let host = self.local_host()?;
        let view = self.show(name)?;
        let context = view
            .runs
            .iter()
            .find(|context| context.id == run)
            .ok_or_else(|| anyhow!("run {run:x} is not one of {name}'s"))?;
        ensure!(
            context.parent_owned,
            "run {run:x} of {name} is not node-owned: its unit's settlement finishes it"
        );
        ensure!(
            context.parent_host == [host],
            "run {run:x} of {name} is not parented by this host's node"
        );
        let mistral = context
            .provider
            .iter()
            .any(|provider| provider == Provider::Mistral.name());
        let handoff = Handoff::new(&self.launch.state_dir, name);
        handoff.close(run)?;
        if matches!(exit, ChildExit::Exited { .. }) && context.provider == [Provider::Claude.name()]
        {
            if let Some(projects) = &self.launch.claude_projects {
                handoff.finish_claude(run, projects, &claude_session_for(run))?;
            }
        }
        if matches!(exit, ChildExit::Exited { .. }) && context.provider == [Provider::Codex.name()] {
            handoff.finish_codex(run, &self.launch.state_dir, name)?;
        }
        if matches!(
            exit,
            ChildExit::Exited {
                code: Some(3),
                signal: None
            }
        ) && context.provider == [Provider::Agy.name()]
            && !context.ended()
        {
            handoff.finish_agy(
                run,
                &self.launch.file(name, "agy"),
                &self.launch.file(name, "report"),
            )?;
        }
        if let ChildExit::NotStarted { error } = &exit {
            use std::io::Write as _;
            let note = format!("zooid: the node could not start run {run:x}: {error}\n");
            if let Ok(mut log) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.launch.file(name, "log"))
            {
                let _ = log.write_all(note.as_bytes());
            }
        }
        let usage = if mistral {
            let state = std::fs::canonicalize(&self.launch.state_dir)
                .with_context(|| format!("state {}", self.launch.state_dir.display()))?;
            Some(
                state
                    .join(format!("{name}.{run:x}.vibe"))
                    .join("output")
                    .join("export.json"),
            )
        } else {
            None
        };
        let settled = self.settle(&SettleRequest {
            name: name.to_owned(),
            run,
            exit: exit.exit(),
            report: Some(self.launch.file(name, "report")),
            usage,
        })?;
        let next =
            match exit {
                ChildExit::Exited { .. } => next_context_due(&self.show(name)?, run, host)
                    .ok()
                    .map(|_| LaunchRequest::Next {
                        name: name.to_owned(),
                        after: run,
                    }),
                ChildExit::NotStarted { .. } | ChildExit::Lost => None,
            };
        Ok(Finished { settled, next })
    }

    /// Record that node-owned run `run` of `name` outlived its closed
    /// input ([`TAG_STOPPED_UNEXITED_RUN`]): its claimed feeder ended with
    /// the context over, its input closed, and the child was still there
    /// when its grace ([`ChildSpec::grace`]) ran out. Called before the
    /// node ends the child, as [`Spawn::outlive_input`] tags before it has a
    /// unit stopped: however fast the child then ends, its finish finds the
    /// tag. Nothing is stopped here.
    pub fn outlived_input(&self, name: &str, run: Id) -> Result<()> {
        self.own_child(name, run, false, "reading the run that outlived its input")?;
        self.publish(entity! { ExclusiveId::force_ref(&run) @
            metadata::tag: TAG_STOPPED_UNEXITED_RUN,
        })
    }

    /// Record that this host's node stopped node-owned run `run` of `name`
    /// on its own way down ([`TAG_PARENT_STOPPED_RUN`]), before it asks the
    /// child to end: the zooid did not choose that end, so its context comes
    /// back with the node. Only for a run this node parents that has no
    /// recorded end; a stop that follows a declaration is not this.
    pub fn parent_stopped(&self, name: &str, run: Id) -> Result<()> {
        self.own_child(name, run, true, "reading the run its node stops")?;
        self.publish(entity! { ExclusiveId::force_ref(&run) @
            metadata::tag: TAG_PARENT_STOPPED_RUN,
        })
    }

    /// That run `run` of `name` is one this host's node parents, and, when
    /// `live`, that it has no recorded end: what the node checks before it
    /// records something about its own child ([`Self::parent_stopped`],
    /// [`Self::outlived_input`]).
    ///
    /// Read over what is here ([`observe_scope_partial`]), not over a
    /// complete Spawn view. The node makes these records on its way down or
    /// past a grace, while a foundation synced from elsewhere may not be
    /// readable yet, and a record it cannot make then is never made: on
    /// Stars such runs ended lost and did not come back by themselves (goal
    /// d2078513, note 3447a8bb). For a run whose own commit is read, no
    /// unread foundation can change the answer: its parentage is committed
    /// with the run itself ([`Self::commit`]), and its end only by the node
    /// that parents it when it finishes the run ([`Self::finish`]), which it
    /// has not done for a child it still holds. So the facts read decide. A
    /// zooid or run the read does not find while foundations are unread is
    /// that incomplete read, attested as pending before anything was written.
    fn own_child(&self, name: &str, run: Id, live: bool, stage: &'static str) -> Result<()> {
        let host = self.local_host()?;
        observe_scope_partial(
            &self.storage,
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _, unread| {
                let unfound = |why: anyhow::Error| {
                    if unread.is_empty() {
                        return why;
                    }
                    let incomplete = crate::storage::IncompleteAttachedRead {
                        unread: unread.clone(),
                    };
                    super::super::declaration::attest_prewrite_incomplete(
                        anyhow::Error::new(incomplete).context(format!("{why:#}")),
                        false,
                        stage,
                    )
                };
                let view = show_in(facts, reader, name).map_err(unfound)?;
                let context = view
                    .runs
                    .iter()
                    .find(|context| context.id == run)
                    .ok_or_else(|| unfound(anyhow!("run {run:x} is not one of {name}'s")))?;
                ensure!(
                    context.parent_owned && context.parent_host == [host],
                    "run {run:x} of {name} is not parented by this host's node"
                );
                ensure!(
                    !live || !context.ended(),
                    "run {run:x} of {name} has already ended ({}): its node did not stop it",
                    describe_end(context)
                );
                Ok(())
            },
        )
    }

    /// This host's node-owned runs with no recorded end: what a node
    /// starting up finishes, as lost, before it launches anything.
    pub fn unfinished(&self) -> Result<Vec<UnfinishedRun>> {
        let host = self.local_host()?;
        self.unfinished_parented(None)?
            .into_iter()
            .filter(|parented| parented.hosts == [host])
            .map(|parented| match parented.names.as_slice() {
                [name] => Ok(UnfinishedRun {
                    name: name.clone(),
                    run: parented.run,
                }),
                names => bail!(
                    "run {:x}'s zooid {:x} has {} names",
                    parented.run,
                    parented.spawn,
                    names.len()
                ),
            })
            .collect()
    }

    /// The node-owned runs with no recorded end, of zooid `spawn` or of
    /// every zooid.
    pub(super) fn unfinished_parented(&self, spawn: Option<Id>) -> Result<Vec<ParentedRun>> {
        self.observe(|facts, reader| {
            let mut found = Vec::new();
            let tagged = find!(
                (run: Id, of: Id),
                pattern!(facts, [{ ?run @
                    metadata::tag: TAG_PARENT_OWNED_RUN,
                    attrs::of: ?of,
                }])
            )
            .collect::<Vec<_>>();
            for (run, of) in tagged {
                if spawn.is_some_and(|spawn| spawn != of) {
                    continue;
                }
                if find!(
                    at: IntervalValue,
                    pattern!(facts, [{ run @ metadata::finished_at: ?at }])
                )
                .next()
                .is_some()
                {
                    continue;
                }
                found.push(ParentedRun {
                    spawn: of,
                    run,
                    hosts: find!(host: HostKey, pattern!(facts, [{ run @ attrs::host: ?host }]))
                        .collect(),
                    names: find!(
                        handle: TextHandle,
                        pattern!(facts, [{ of @ attrs::name: ?handle }])
                    )
                    .filter_map(|handle| read_text(reader, handle))
                    .collect(),
                });
            }
            Ok(found)
        })
    }
}
