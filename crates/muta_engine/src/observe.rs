//! Run observation: lets a frontend (CLI, agent harness, UI) see what the
//! runner is doing *while* it runs, instead of only getting results at the
//! end.
//!
//! The runner never interprets events; it only emits them. Observers must be
//! cheap and non-blocking: callbacks run on worker/IO threads, inline with
//! result collection.

use crate::mutate::Mutant;
use crate::runner::MutantOutcome;

pub enum Event<'a> {
    /// The execution plan is known (emitted once, before any worker starts).
    Planned {
        /// Mutants handed to the runner.
        total: usize,
        /// Mutants that will run via the direct-exec fast path.
        direct: usize,
        /// Mutants that will run through a pytest worker.
        pytest: usize,
        /// Mutants resolved to ERROR without running (mutated source does
        /// not parse).
        syntax_skipped: usize,
    },
    /// A persistent worker process was spawned (or respawned after a death
    /// or a timeout; `attempt` counts spawns of this worker).
    WorkerStarted {
        worker: usize,
        pid: u32,
        attempt: usize,
    },
    /// A worker took a mutant from the shared queue.
    MutantStarted { worker: usize, mutant: &'a Mutant },
    /// A verdict is final for one mutant.
    MutantFinished {
        /// `None` when no worker produced it (syntax skip, legacy
        /// per-mutant subprocess mode, batch failure).
        worker: Option<usize>,
        outcome: &'a MutantOutcome,
        /// The mutant's own cost, excluding interpreter startup.
        ms: u64,
        /// Verdict came from the direct-exec path (no pytest collection).
        direct: bool,
    },
    /// One line the worker wrote to stderr (interpreter tracebacks, plugin
    /// diagnostics). Delivered as it is written, not at worker exit.
    WorkerLog { worker: usize, line: &'a str },
    /// The worker process is done (all answered, or it died / stalled).
    WorkerFinished {
        worker: usize,
        completed: usize,
        /// Worker stopped answering within its deadline.
        timed_out: bool,
    },
}

pub trait Observer: Send + Sync {
    fn on_event(&self, ev: &Event<'_>);
}
