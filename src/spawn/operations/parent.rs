//! Node-owned launches, contract v0 (goal fd6af1f2; CC 7fc5dcb6, Astra's
//! rules on goal 63c5ff1d). The running node is the parent of each context it
//! launches: it commits the run before any process exists
//! ([`Spawn::commit`]), spawns the process itself from the [`ChildSpec`] the
//! commit returns, holds the process's input and drives the claimed feeder on
//! it ([`ChildSpec::feed_request`], [`Spawn::feed`]), reaps it, and finishes
//! it by its run ([`Spawn::finish`]). A successor that is due comes back from
//! the finish as a [`LaunchRequest`] for the same parent to commit and start;
//! nothing here starts a waiter or a unit.
//!
//! [`SystemdLauncher`] stays the transitional implementation of the same
//! contract: a unit is its process's parent, and its stop-post settlement its
//! finish. The child's script is still the unit script (bash as the exec
//! wrapper for its environment and secrets), marked transitional with it.

use super::*;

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
    pub program: PathBuf,
    pub args: Vec<String>,
    pub workdir: PathBuf,
    /// The child's stdout and stderr are appended here, as the unit's are.
    pub log: PathBuf,
    /// The node holds the child's input and drives the claimed feeder on it
    /// ([`Self::feed_request`]); otherwise its input is `/dev/null`.
    pub fed: bool,
    /// How long the node waits for the child once the feeder has closed its
    /// input before it ends the child.
    pub grace: Duration,
}

impl ChildSpec {
    /// The command that starts the child, its input piped when fed.
    pub fn command(&self) -> Result<Command> {
        bail!("not yet: the node-owned child of {}", self.name)
    }

    /// The claimed feeder's request for this child's input.
    pub fn feed_request(&self, interval: Duration) -> FeedRequest {
        FeedRequest {
            name: self.name.clone(),
            run: self.run,
            interval,
            rounds: None,
            claimed: true,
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
    /// exec). Its exit is unknown; nothing is withdrawn, no successor starts.
    Lost,
}

impl ChildExit {
    pub fn from_status(status: std::process::ExitStatus) -> Self {
        use std::os::unix::process::ExitStatusExt as _;
        Self::Exited {
            code: status.code(),
            signal: status.signal(),
        }
    }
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

impl Spawn {
    /// Prepare and record a node-owned launch, starting nothing.
    pub fn commit(&self, request: &LaunchRequest) -> Result<Commit> {
        let _ = request;
        bail!("not yet: node-owned commits")
    }

    /// Finish node-owned run `run` of `name` by how its parent saw it end.
    pub fn finish(&self, name: &str, run: Id, exit: ChildExit) -> Result<Finished> {
        let _ = exit;
        bail!("not yet: finishing {name} run {run:x}")
    }

    /// This host's node-owned runs with no recorded end.
    pub fn unfinished(&self) -> Result<Vec<UnfinishedRun>> {
        bail!("not yet: unfinished node-owned runs")
    }
}
