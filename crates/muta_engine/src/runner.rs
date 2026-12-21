// diag: no-op comment
//! Parallel test execution for mutants.
//!
//! Design goals:
//!  - one interpreter startup per mutant is the floor; we batch many mutants
//!    into a single pytest process via a mutation hook module (`muta_runner`),
//!    so the cost of python startup is amortised.
//!  - workers are OS processes (no GIL contention), scheduled by rayon.
//!  - every mutant verdict is keyed by (file content hash, mutant id, test
//!    config hash) so reruns only execute what changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::mutate::Mutant;
use crate::observe::{Event, Observer};
use crate::source::SourceFile;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TestVerdict {
    /// Tests passed: mutant survived.
    Survived,
    /// Tests failed: mutant killed.
    Killed,
    /// Test run timed out.
    Timeout,
    /// Mutant failed to even import (syntax error after mutation, or the
    /// mutation broke module loading). Treated as killed if it breaks
    /// collection, otherwise reported separately.
    Error,
}

impl TestVerdict {
    pub fn is_kill(&self) -> bool {
        matches!(self, TestVerdict::Killed | TestVerdict::Error)
    }
}

#[derive(Debug, Clone)]
pub struct RunConfig {
    /// pytest arguments, e.g. ["tests/", "-x", "-q"].
    pub test_args: Vec<String>,
    /// python executable (uv run python / .venv/bin/python / python3).
    pub python: String,
    /// per-mutant timeout in seconds.
    pub timeout_secs: u64,
    /// number of mutants to batch per pytest process.
    pub batch_size: usize,
    /// parallel worker processes.
    pub jobs: usize,
    /// extra dirs to prepend to PYTHONPATH (sitecustomize hook location).
    pub hook_dir: PathBuf,
    /// reuse one pytest process for many mutants (persistent worker mode).
    pub worker_mode: bool,
    /// skip pytest for mutants covered by a statically-planned direct test
    /// call (canary-proven; falls back to pytest on any uncertainty).
    pub direct_exec: bool,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            test_args: vec!["tests".to_string(), "-q".to_string()],
            python: "python3".to_string(),
            timeout_secs: 30,
            batch_size: 64,
            jobs: num_cpus::get(),
            hook_dir: PathBuf::new(),
            worker_mode: false,
            direct_exec: false,
        }
    }
}

/// Result of running one mutant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MutantOutcome {
    pub mutant_id: u64,
    pub path: String,
    pub line: u32,
    pub col: u32,
    pub operator: String,
    pub verdict: TestVerdict,
    /// pytest exit code / detail for debugging survivors.
    pub detail: String,
}

/// The runner applies mutants to a temp copy of the project and executes the
/// test suite. Mutation is done via a `sitecustomize`-style hook: we set
/// MUTA_TARGET=<file> and MUTA_REPLACEMENT=<base64 range> env vars; the hook
/// patches the module on import. This avoids copying the whole tree per
/// mutant.
pub struct Runner {
    cfg: RunConfig,
    root: PathBuf,
    observer: Option<Arc<dyn Observer>>,
    /// Monotonic worker id across all batches of one run.
    next_worker: AtomicUsize,
}

/// Emit a `MutantFinished` event if anyone is listening.
fn notify_finished(
    obs: &Option<Arc<dyn Observer>>,
    worker: Option<usize>,
    outcome: &MutantOutcome,
    ms: u64,
    direct: bool,
    next: Option<&Mutant>,
) {
    if let Some(o) = obs {
        o.on_event(&Event::MutantFinished {
            worker,
            outcome,
            ms,
            direct,
            next,
        });
    }
}

impl Runner {
    pub fn new(root: impl Into<PathBuf>, cfg: RunConfig) -> Self {
        Self {
            cfg,
            root: root.into(),
            observer: None,
            next_worker: AtomicUsize::new(0),
        }
    }

    /// Receive progress events while `run` executes.
    pub fn with_observer(mut self, observer: Arc<dyn Observer>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn cfg(&self) -> &RunConfig {
        &self.cfg
    }

    /// Run all mutants, batched and parallel.
    pub fn run(
        &self,
        mutants: &[Mutant],
        files: &HashMap<Arc<str>, SourceFile>,
    ) -> Result<Vec<MutantOutcome>> {
        // Syntax-error skip: a mutant whose mutated source does not parse can
        // never be imported; its verdict is a deterministic ERROR without
        // running anything (the pytest path would only pay collection cost to
        // discover the same SyntaxError). Gated on worker_mode: the legacy
        // per-mutant subprocess path keeps its own (exit-code) verdicts.
        let _syntax_t0 = std::time::Instant::now();
        let syntax_broken: std::collections::HashSet<u64> = if self.cfg.worker_mode {
            crate::plan::syntax_error_mutants(mutants, files)
        } else {
            std::collections::HashSet::new()
        };
        if std::env::var("MUTA_DEBUG").is_ok() {
            eprintln!("[muta] syntax check: {:.2?}", _syntax_t0.elapsed());
        }
        let (runnable, broken): (Vec<&Mutant>, Vec<&Mutant>) =
            mutants.iter().partition(|m| !syntax_broken.contains(&m.id));
        if !broken.is_empty() && std::env::var("MUTA_DEBUG").is_ok() {
            eprintln!(
                "[muta] syntax-error skip: {} mutant(s) -> ERROR without running",
                broken.len()
            );
        }
        let broken_outcomes: Vec<MutantOutcome> = broken
            .iter()
            .map(|m| MutantOutcome {
                mutant_id: m.id,
                path: m.path.to_string(),
                line: m.line,
                col: m.col,
                operator: format!("{:?}", m.operator),
                verdict: TestVerdict::Error,
                detail: "syntax error: mutated source does not parse".into(),
            })
            .collect();
        for o in &broken_outcomes {
            notify_finished(&self.observer, None, o, 0, false, None);
        }
        let runnable: Vec<Mutant> = runnable.into_iter().cloned().collect();
        if runnable.is_empty() {
            let mut outcomes = broken_outcomes;
            outcomes.sort_by_key(|o| o.mutant_id);
            return Ok(outcomes);
        }
        let mutants = &runnable;
        // Static direct-exec plan: which mutants can skip pytest entirely.
        let _plan_t0 = std::time::Instant::now();
        let plans = if self.cfg.direct_exec {
            crate::plan::plan_for_mutants(&self.root, mutants, files)
        } else {
            HashMap::new()
        };
        if std::env::var("MUTA_DEBUG").is_ok() {
            eprintln!("[muta] planning: {:.2?}", _plan_t0.elapsed());
        }
        if std::env::var("MUTA_DEBUG").is_ok() {
            eprintln!(
                "[muta] direct-exec planned {}/{} mutants (direct_exec={})",
                plans.len(),
                mutants.len(),
                self.cfg.direct_exec
            );
        }
        if let Some(obs) = &self.observer {
            obs.on_event(&Event::Planned {
                total: mutants.len() + broken_outcomes.len(),
                direct: plans.len(),
                pytest: mutants.len() - plans.len(),
                syntax_skipped: broken_outcomes.len(),
            });
        }
        let batches: Vec<&[Mutant]> = mutants.chunks(self.cfg.batch_size.max(1)).collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.cfg.jobs)
            .build()
            .context("failed to build rayon pool")?;
        let results: Vec<Vec<MutantOutcome>> = pool.install(|| {
            batches
                .into_par_iter()
                .map(|batch| match self.run_batch(batch, files, &plans) {
                    Ok(outcomes) => outcomes,
                    Err(e) => {
                        // one batch failing must not kill the run: mark all its
                        // mutants as Error and continue.
                        eprintln!("batch failed: {e:#}");
                        batch
                            .iter()
                            .map(|m| {
                                let o = MutantOutcome {
                                    mutant_id: m.id,
                                    path: m.path.to_string(),
                                    line: m.line,
                                    col: m.col,
                                    operator: format!("{:?}", m.operator),
                                    verdict: TestVerdict::Error,
                                    detail: format!("batch error: {e}"),
                                };
                                notify_finished(&self.observer, None, &o, 0, false, None);
                                o
                            })
                            .collect()
                    }
                })
                .collect()
        });
        let mut outcomes = results.into_iter().flatten().collect::<Vec<_>>();
        outcomes.extend(broken_outcomes);
        Ok(outcomes)
    }

    fn run_batch(
        &self,
        batch: &[Mutant],
        _files: &HashMap<Arc<str>, SourceFile>,
        plans: &HashMap<u64, crate::plan::DirectPlan>,
    ) -> Result<Vec<MutantOutcome>> {
        if self.cfg.worker_mode {
            // One long-lived pytest process per chunk serves many mutants:
            // interpreter + pytest startup is paid once, per-mutant cost is
            // just collection + execution with purged import state.
            Ok(self.run_worker_mode(batch, plans))
        } else {
            let outcomes: Vec<MutantOutcome> = batch
                .par_iter()
                .map(|m| {
                    let t = std::time::Instant::now();
                    let o = self.run_single(m);
                    notify_finished(
                        &self.observer,
                        None,
                        &o,
                        t.elapsed().as_millis() as u64,
                        false,
                        None,
                    );
                    o
                })
                .collect();
            Ok(outcomes)
        }
    }

    /// Persistent-worker mode: a few long-lived python processes each own a
    /// chunk of the mutants and serve them back to back, so interpreter and
    /// pytest startup are paid once per worker instead of once per mutant.
    ///
    /// A worker that outlives `--timeout` on one mutant, or dies, is killed
    /// and respawned, and ONLY the mutant it was running is blamed; the rest
    /// of its chunk carries on with a fresh process. Workers run in their own
    /// threads, truly concurrently.
    fn run_worker_mode(
        &self,
        mutants: &[Mutant],
        plans: &HashMap<u64, crate::plan::DirectPlan>,
    ) -> Vec<MutantOutcome> {
        if mutants.is_empty() {
            return Vec::new();
        }
        // Each worker pays a one-time fixed cost (interpreter startup plus the
        // test module imports, ~60-90ms), so a worker needs a few mutants to
        // earn its keep: ask for one worker per MIN_MUTANTS_PER_WORKER
        // mutants, up to --jobs. The old hard cap of 4 left most cores idle
        // on real projects: measured on markupsafe (253 mutants) 4 workers
        // 56s, 8 workers 31s, 16 workers 16s, 28 workers 10.5s, with
        // identical verdicts; small suites are unaffected (a 50-mutant run
        // takes 0.30s at 4, 12 or 25 workers).
        const MIN_MUTANTS_PER_WORKER: usize = 4;
        let nworkers = self
            .cfg
            .jobs
            .max(1)
            .min(mutants.len().div_ceil(MIN_MUTANTS_PER_WORKER));
        // Dynamic dispatch over many small chunks instead of one static
        // partition per worker. A static partition strands a worker on a
        // hanging or slow (full-pytest) mutant while the rest idle at the
        // tail; here each worker claims the next chunk from a shared atomic
        // counter whenever its process answers, so fast workers steal work
        // from slow ones and the last chunk starts as early as possible.
        // Risky mutants (inside a loop body, where a mutation can change
        // termination) are ordered first so any hang starts at worker
        // startup and its --timeout expires in parallel with all the cheap
        // work, instead of after a prefix of cheap mutants. Verdicts are
        // keyed by mutant id, not position, so this is correctness-neutral.
        // Within a chunk, non-loop mutants still run first so a hang
        // strands at most a couple of mutants.
        let mut ordered: Vec<Mutant> = mutants.to_vec();
        ordered.sort_by_key(|m| !m.in_loop);
        let chunk = ordered.len().div_ceil((nworkers * 2).max(1)).max(1);
        let mut specs: Vec<Vec<Mutant>> = Vec::new();
        for chunk_mutants in ordered.chunks(chunk) {
            let mut c: Vec<Mutant> = chunk_mutants.to_vec();
            c.sort_by_key(|m| !m.in_loop);
            specs.push(c);
        }
        let worker_base = self.next_worker.fetch_add(nworkers, Ordering::Relaxed);
        let spawn = Arc::new(self.worker_spawn());
        let plans_ref = Arc::new(plans.clone());
        let timeout_secs = self.cfg.timeout_secs;
        let next = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Vec<MutantOutcome>)>();
        let nthreads = nworkers.min(specs.len());
        let mut join_handles = Vec::with_capacity(nthreads);
        for idx in 0..nthreads {
            let tx = tx.clone();
            let spawn = Arc::clone(&spawn);
            let plans = Arc::clone(&plans_ref);
            let next = Arc::clone(&next);
            let observer = self.observer.clone();
            let worker = worker_base + idx;
            let specs_ref: Vec<Vec<Mutant>> = specs.clone();
            let n_mutants = mutants.len();
            join_handles.push(std::thread::spawn(move || {
                let mut out: Vec<MutantOutcome> = Vec::with_capacity(n_mutants);
                loop {
                    let ci = next.fetch_add(1, Ordering::Relaxed);
                    if ci >= specs_ref.len() {
                        break;
                    }
                    out.extend(run_worker_chunk(
                        &specs_ref[ci],
                        &spawn,
                        timeout_secs,
                        &plans,
                        worker,
                        &observer,
                    ));
                }
                let _ = tx.send((idx, out));
            }));
        }
        drop(tx);
        let mut by_idx: Vec<Option<Vec<MutantOutcome>>> = (0..nthreads).map(|_| None).collect();
        for (idx, out) in rx.iter() {
            if let Some(slot) = by_idx.get_mut(idx) {
                *slot = Some(out);
            }
        }
        for h in join_handles {
            let _ = h.join();
        }
        let mut outcomes = Vec::with_capacity(mutants.len());
        let mut reported = 0usize;
        for slot in by_idx.iter().flatten() {
            reported += slot.len();
            outcomes.extend(slot.iter().cloned());
        }
        if reported < mutants.len() {
            // A worker thread died mid-run: synthesize Error for every
            // mutant without an outcome so no mutant is silently dropped.
            let done: std::collections::HashSet<u64> =
                outcomes.iter().map(|o| o.mutant_id).collect();
            for m in mutants {
                if !done.contains(&m.id) {
                    let o = outcome(m, TestVerdict::Error, "worker thread missing".into());
                    notify_finished(&self.observer, None, &o, 0, false, None);
                    outcomes.push(o);
                }
            }
        }
        outcomes
    }

    fn worker_spawn(&self) -> WorkerSpawn {
        WorkerSpawn {
            python: self.cfg.python.clone(),
            root: self.root.clone(),
            hook_dir: self.cfg.hook_dir.clone(),
            env: self.worker_env(),
        }
    }

    fn worker_env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("MUTA_ROOT".to_string(), self.root.display().to_string()),
            (
                "MUTA_TEST_ARGS".to_string(),
                self.cfg.test_args.join("\u{1}"),
            ),
            (
                "MUTA_TIMEOUT".to_string(),
                self.cfg.timeout_secs.to_string(),
            ),
        ];
        if std::env::var("MUTA_WORKER_DEBUG").is_ok() {
            env.push(("MUTA_WORKER_DEBUG".to_string(), "1".to_string()));
            let dbg_path = std::env::var("MUTA_WORKER_DEBUG_LOG")
                .unwrap_or_else(|_| format!("{}/.muta_worker_dbg.log", self.root.display()));
            env.push(("MUTA_WORKER_DEBUG_LOG".to_string(), dbg_path));
        }
        if !self.cfg.hook_dir.as_os_str().is_empty() {
            let existing = std::env::var("PYTHONPATH").unwrap_or_default();
            let new = if existing.is_empty() {
                self.cfg.hook_dir.display().to_string()
            } else {
                format!("{}:{}", self.cfg.hook_dir.display(), existing)
            };
            env.push(("PYTHONPATH".to_string(), new));
        }
        env
    }
}

struct WorkerSpawn {
    python: String,
    root: PathBuf,
    hook_dir: PathBuf,
    env: Vec<(String, String)>,
}

fn spawn_worker(sp: &WorkerSpawn) -> std::io::Result<std::process::Child> {
    let mut cmd = Command::new(&sp.python);
    cmd.arg("-c")
        .arg(WORKER_SCRIPT)
        .arg(&sp.root)
        .arg(&sp.hook_dir);
    cmd.current_dir(&sp.root);
    cmd.envs(sp.env.iter().map(|(k, v)| (k, v)));
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.spawn()
}

fn outcome(m: &Mutant, verdict: TestVerdict, detail: String) -> MutantOutcome {
    MutantOutcome {
        mutant_id: m.id,
        path: m.path.to_string(),
        line: m.line,
        col: m.col,
        operator: format!("{:?}", m.operator),
        verdict,
        detail,
    }
}

fn reap(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Why a worker process stopped serving its queue.
enum Failure {
    /// Never got ready (spawn failure, crash or hang during startup). Not
    /// attributable to any mutant.
    Startup(String),
    /// The process exited (crash, `os._exit`, OOM kill) while running a
    /// mutant; carries its exit status.
    Died(String),
    /// A mutant ran past `--timeout`; the worker was killed.
    TimedOut,
}

/// One worker's whole chunk of mutants. Guarantees one outcome per mutant:
/// when the process dies or hangs, the mutant it was running gets the blame
/// (Error / Timeout) and a fresh process serves the remainder.
fn run_worker_chunk(
    batch: &[Mutant],
    spawn: &WorkerSpawn,
    timeout_secs: u64,
    plans: &HashMap<u64, crate::plan::DirectPlan>,
    worker: usize,
    observer: &Option<Arc<dyn Observer>>,
) -> Vec<MutantOutcome> {
    let timeout = std::time::Duration::from_secs(timeout_secs.max(1));
    let mut out: Vec<MutantOutcome> = Vec::with_capacity(batch.len());
    let mut attempt = 0usize;
    let mut startup_failures = 0usize;
    let mut timeouts = 0usize;
    let push = |out: &mut Vec<MutantOutcome>, m: &Mutant, v: TestVerdict, detail: String| {
        let o = outcome(m, v, detail);
        notify_finished(observer, Some(worker), &o, 0, false, None);
        out.push(o);
    };
    while out.len() < batch.len() {
        let rest = &batch[out.len()..];
        let (answered, failure) = run_worker_session(
            rest,
            batch.len(),
            spawn,
            timeout,
            plans,
            worker,
            attempt,
            observer,
        );
        out.extend(answered);
        attempt += 1;
        let Some(failure) = failure else { break };
        match failure {
            Failure::Startup(why) => {
                startup_failures += 1;
                if startup_failures >= 2 {
                    // Not the mutants' fault and retrying will not help.
                    let detail = format!("worker failed to start twice: {why}");
                    for m in &batch[out.len()..] {
                        push(&mut out, m, TestVerdict::Error, detail.clone());
                    }
                }
            }
            Failure::Died(status) => {
                startup_failures = 0;
                let m = &batch[out.len()];
                let detail = format!(
                    "worker process died while running this mutant ({status}); worker restarted"
                );
                push(&mut out, m, TestVerdict::Error, detail);
            }
            Failure::TimedOut => {
                startup_failures = 0;
                timeouts += 1;
                let m = &batch[out.len()];
                let detail = format!(
                    "mutant exceeded --timeout {}s; worker killed and restarted",
                    timeout.as_secs()
                );
                push(&mut out, m, TestVerdict::Timeout, detail);
            }
        }
    }
    if let Some(o) = observer {
        o.on_event(&Event::WorkerFinished {
            worker,
            completed: out.len(),
            assigned: batch.len(),
            timed_out: timeouts > 0,
        });
    }
    out
}

fn request_line(m: &Mutant, plans: &HashMap<u64, crate::plan::DirectPlan>) -> String {
    // An "R " prefix marks a loop-body mutant: the worker enables its
    // hang detector on the pytest path for it.
    let body = match plans.get(&m.id) {
        Some(plan) => {
            // Direct-exec request:
            // D <start>:<end>:<rep>:<target> <baseline_mods_b64> <run_mods_b64>
            // The baseline (unmutated measurement) always uses the full
            // test set; the mutated run uses only the narrowed subset of
            // test functions that can reach the mutated function.
            let encode = |fns: &Vec<Vec<String>>| {
                let mut mods = String::new();
                for (trel, fs) in plan.test_modules.iter().zip(fns.iter()) {
                    mods.push_str(trel);
                    mods.push('|');
                    mods.push_str(&fs.join(","));
                    mods.push('\n');
                }
                base64(mods.as_bytes())
            };
            format!(
                "D {}:{}:{}:{} {} {}\n",
                m.start,
                m.end,
                base64(&m.replacement),
                m.path,
                encode(&plan.test_functions),
                encode(&plan.run_test_functions)
            )
        }
        None => format!(
            "{}:{}:{}:{}\n",
            m.start,
            m.end,
            base64(&m.replacement),
            m.path
        ),
    };
    if m.in_loop {
        format!("R {body}")
    } else {
        body
    }
}

/// One worker process serving `slice` in order. Returns the verdicts it
/// produced and, if it stopped early, why. The per-mutant clock starts when
/// the worker becomes ready or answers the previous mutant (requests are
/// pipelined, so a mutant's cost is the gap between consecutive answers).
#[allow(clippy::too_many_arguments)]
fn run_worker_session(
    slice: &[Mutant],
    assigned: usize,
    spawn: &WorkerSpawn,
    timeout: std::time::Duration,
    plans: &HashMap<u64, crate::plan::DirectPlan>,
    worker: usize,
    attempt: usize,
    observer: &Option<Arc<dyn Observer>>,
) -> (Vec<MutantOutcome>, Option<Failure>) {
    use std::io::{BufRead, Write};
    use std::time::{Duration, Instant};
    let mut child = match spawn_worker(spawn) {
        Ok(c) => c,
        Err(e) => {
            return (
                Vec::new(),
                Some(Failure::Startup(format!("spawn failed: {e}"))),
            );
        }
    };
    if let Some(o) = observer {
        o.on_event(&Event::WorkerStarted {
            worker,
            pid: child.id(),
            assigned,
            attempt,
            first: slice.first(),
        });
    }
    // stdin: a writer thread feeds every request, then parks holding the pipe
    // open (EOF would make the worker spin on "BYE") until the session ends.
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    if let Some(mut stdin) = child.stdin.take() {
        let lines: Vec<String> = slice.iter().map(|m| request_line(m, plans)).collect();
        std::thread::spawn(move || {
            for l in lines {
                if stdin
                    .write_all(l.as_bytes())
                    .and_then(|_| stdin.flush())
                    .is_err()
                {
                    return;
                }
            }
            let _ = stop_rx.recv();
        });
    }
    // stdout: one response line per mutant, read on a dedicated thread.
    let (rtx, rrx) = std::sync::mpsc::channel::<String>();
    if let Some(o) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut r = std::io::BufReader::new(o);
            let mut buf: Vec<u8> = Vec::new();
            loop {
                buf.clear();
                match r.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let s = String::from_utf8_lossy(&buf)
                            .trim_end_matches(['\n', '\r'])
                            .to_string();
                        if rtx.send(s).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    // stderr: streamed line by line to the observer (tracebacks must be
    // visible while a worker is hung, not only after it dies), and kept
    // (bounded) for MUTA_DEBUG output.
    let (etx, erx) = std::sync::mpsc::channel::<String>();
    if let Some(e) = child.stderr.take() {
        let observer = observer.clone();
        std::thread::spawn(move || {
            let mut all = String::new();
            let mut r = std::io::BufReader::new(e);
            let mut buf: Vec<u8> = Vec::new();
            loop {
                buf.clear();
                match r.read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let line = String::from_utf8_lossy(&buf);
                        if let Some(o) = &observer {
                            o.on_event(&Event::WorkerLog {
                                worker,
                                line: line.trim_end_matches(['\n', '\r']),
                            });
                        }
                        if all.len() < 64 * 1024 {
                            all.push_str(&line);
                        }
                    }
                }
            }
            let _ = etx.send(all);
        });
    }
    let started = Instant::now();
    let finish =
        |child: &mut std::process::Child, answered: Vec<MutantOutcome>, f: Option<Failure>| {
            reap(child);
            drop(stop_tx);
            if std::env::var("MUTA_DEBUG").is_ok()
                && let Ok(s) = erx.recv_timeout(Duration::from_millis(200))
            {
                eprintln!(
                    "[muta] worker {worker} stderr ({:.2?}): {}",
                    started.elapsed(),
                    &s[..s.len().min(500)]
                );
            }
            (answered, f)
        };
    // Handshake: the worker prints READY once its interpreter is set up.
    let startup = Duration::from_secs(30) + timeout;
    match rrx.recv_timeout(startup) {
        Ok(l) if l == "READY" => {}
        Ok(other) => {
            let why = format!("unexpected first line from worker: {other:?}");
            return finish(&mut child, Vec::new(), Some(Failure::Startup(why)));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let why = format!("worker not ready after {}s", startup.as_secs());
            return finish(&mut child, Vec::new(), Some(Failure::Startup(why)));
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let why = format!("worker exited during startup ({})", exit_desc(&mut child));
            return finish(&mut child, Vec::new(), Some(Failure::Startup(why)));
        }
    }
    let mut answered: Vec<MutantOutcome> = Vec::with_capacity(slice.len());
    let mut last = Instant::now();
    for (i, m) in slice.iter().enumerate() {
        let wait = timeout.saturating_sub(last.elapsed());
        let resp = match rrx.recv_timeout(wait) {
            Ok(r) => r,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                return finish(&mut child, answered, Some(Failure::TimedOut));
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let status = exit_desc(&mut child);
                return finish(&mut child, answered, Some(Failure::Died(status)));
            }
        };
        let o = parse_worker_resp(m, &resp);
        let now = Instant::now();
        notify_finished(
            observer,
            Some(worker),
            &o,
            now.duration_since(last).as_millis() as u64,
            plans.contains_key(&m.id),
            slice.get(i + 1),
        );
        last = now;
        answered.push(o);
    }
    finish(&mut child, answered, None)
}

fn parse_worker_resp(m: &Mutant, resp: &str) -> MutantOutcome {
    let mk = |v: TestVerdict, d: String| MutantOutcome {
        mutant_id: m.id,
        path: m.path.to_string(),
        line: m.line,
        col: m.col,
        operator: format!("{:?}", m.operator),
        verdict: v,
        detail: d,
    };
    if resp == "BYE" {
        return mk(TestVerdict::Error, "worker exited".into());
    }
    if let Some(rest) = resp.strip_prefix("OK ") {
        // OK <code> <detail-on-one-line>
        let mut parts = rest.splitn(2, ' ');
        let code: i32 = parts.next().and_then(|c| c.parse().ok()).unwrap_or(-1);
        let detail = parts.next().unwrap_or("").to_string();
        let v = match code {
            0 => TestVerdict::Survived,
            1 => TestVerdict::Killed,
            2 => TestVerdict::Error,
            3 => TestVerdict::Timeout,
            4 => TestVerdict::Error,
            _ => TestVerdict::Error,
        };
        return mk(v, detail);
    }
    if let Some(rest) = resp.strip_prefix("ERR ") {
        return mk(TestVerdict::Error, rest.to_string());
    }
    mk(TestVerdict::Error, format!("bad worker response: {resp}"))
}

const WORKER_SCRIPT: &str = r#"
import base64, os, sys, time
sys.dont_write_bytecode = True

root = sys.argv[1]
hook_dir = sys.argv[2]
os.chdir(root)
sys.path.insert(0, hook_dir)
os.environ["MUTA_ACTIVE"] = "1"
os.environ["MUTA_ROOT"] = root
test_args = os.environ.get("MUTA_TEST_ARGS", "tests").split("\x01")
timeout_secs = float(os.environ.get("MUTA_TIMEOUT", "30"))

import muta_plugin
sys.meta_path.insert(0, muta_plugin._MutatingFinder())


# --- Early hang detection (never shortens --timeout) ---
# A mutant that merely runs the same tests as the unmutated code is measured
# once per (target, test-set) with no mutation; the mutant is then allowed
# max(8x baseline, baseline + 0.5s) wall time and max(100x, baseline + 20000)
# executions of its own line(s). A true hang exhausts either budget in
# milliseconds; a slow-but-finite test is slow unmutated too, so its baseline
# scales the budget with it. If the baseline itself exceeds --timeout,
# detection is disabled and --timeout governs. When no baseline is available,
# a per-frame absolute budget on mutated-file line events (only reached by a
# single frame invocation spinning) is the fallback. The driver's --timeout
# remains the backstop for every mutant.
try:
    import signal as _signal
except Exception:
    _signal = None


class _HangDetected(BaseException):
    pass


_hung_state = {"v": False}
_cur_line_budget = {}
_cur_base_counts = {}
_baseline_cache = {}
_HANG_ABS_BUDGET = 400000


def _hang_handler(signum, frame):
    _hung_state["v"] = True
    raise _HangDetected("baseline budget exceeded")


def _arm_timer(secs):
    if _signal is None or secs <= 0:
        return False
    _hung_state["v"] = False
    try:
        _signal.signal(_signal.SIGALRM, _hang_handler)
        _signal.setitimer(_signal.ITIMER_REAL, secs)
        return True
    except Exception:
        return False


def _disarm_timer():
    if _signal is not None:
        try:
            _signal.setitimer(_signal.ITIMER_REAL, 0)
        except Exception:
            pass


def _sample_growth(_growth, frame, count, min_count):
    """True if a frame's numeric locals are growing geometrically for a
    sustained run of samples. A finite geometric loop (e.g. power) also
    grows, but it reaches a bound in O(log bound) visits, so it never
    accumulates `min_count` visits at a >=1000x magnitude increase; a
    mutated loop whose bound vanished keeps growing past every sample.
    Sampling inspects locals only every 64/512 line events, so it costs
    nothing on ordinary mutants."""
    mx = 0.0
    for _v in frame.f_locals.values():
        if type(_v) is int or type(_v) is float:
            try:
                _a = abs(_v)
            except Exception:
                continue
            if _a > mx:
                mx = _a
    if mx <= 0:
        return False
    st = _growth.get(id(frame))
    if st is None:
        _growth[id(frame)] = [mx, mx, 0]
        return False
    if st[1] > 0 and mx / st[1] >= 1.3:
        st[2] += 1
    else:
        st[2] = 0
    st[1] = mx
    return st[2] >= 3 and mx >= 1000.0 * st[0] and count >= min_count


def _measure_baseline(target, test_specs):
    """Run the planned tests once, unmutated. Return (duration, line counts
    in the target file) or None if unreliable / slower than --timeout."""
    try:
        purge()
        os.environ.pop("MUTA_TARGET", None)
        os.environ.pop("MUTA_EDIT", None)
        import importlib
        mod = importlib.import_module(target_stem(target))
        cf = getattr(mod, "__file__", None)
        if not cf:
            return None
        cf = os.path.realpath(cf)
        counts = {}

        def _btrace(frame, event, arg):
            if event == "call":
                return _btrace
            if event == "line" and frame.f_code.co_filename == cf:
                counts[frame.f_lineno] = counts.get(frame.f_lineno, 0) + 1
            return _btrace

        _arm_timer(timeout_secs)
        t0 = time.monotonic()
        try:
            for tmod_rel, fnames in test_specs:
                tmod_name = tmod_rel[:-3].replace("/", ".") if tmod_rel.endswith(".py") else tmod_rel.replace("/", ".")
                try:
                    tmod = importlib.import_module(tmod_name)
                except BaseException:
                    continue
                for fname in fnames:
                    fn = getattr(tmod, fname, None)
                    if not callable(fn):
                        continue
                    try:
                        sys.settrace(_btrace)
                        try:
                            fn()
                        finally:
                            sys.settrace(None)
                    except BaseException:
                        if _hung_state["v"]:
                            raise _HangDetected("baseline too slow")
        except _HangDetected:
            return None
        finally:
            _disarm_timer()
            try:
                sys.settrace(None)
            except Exception:
                pass
        return (time.monotonic() - t0, counts)
    except BaseException:
        return None


def _get_baseline(target, mods_b64, test_specs):
    key = (target, mods_b64)
    if key not in _baseline_cache:
        _baseline_cache[key] = _measure_baseline(target, test_specs)
    return _baseline_cache[key]


# realpath cache: purge() calls os.path.realpath per sys.modules entry and
# per path_importer_cache key on EVERY mutant; the paths are stable, so
# memoising them removes most of the syscall cost. Bounded: project trees
# are small and stale entries only ever cost a cache miss.
_rp_cache = {}


def _rp(p):
    r = _rp_cache.get(p)
    if r is None:
        try:
            r = os.path.realpath(p)
        except OSError:
            r = p
        if len(_rp_cache) < 65536:
            _rp_cache[p] = r
    return r


def purge():
    rootreal = _rp(root)
    prefix = rootreal + os.sep
    for name in list(sys.modules):
        mod = sys.modules.get(name)
        f = getattr(mod, "__file__", None)
        if f:
            r = _rp(f)
            if r.startswith(prefix) or r == rootreal:
                del sys.modules[name]
    for key in list(sys.path_importer_cache):
        if _rp(key).startswith(rootreal):
            del sys.path_importer_cache[key]


def _parse_mods(mods_b64):
    specs = []
    for _ln in base64.b64decode(mods_b64).decode().splitlines():
        if not _ln or "|" not in _ln:
            continue
        _trel, _fnames = _ln.split("|", 1)
        specs.append((_trel, _fnames.split(",") if _fnames else []))
    return specs


def run_direct(req):
    global _cur_line_budget, _cur_base_counts
    start, end, rep_b64, target, baseline_b64, run_b64 = req
    mut_lines = set()
    test_specs = []
    try:
        src_bytes = open(os.path.join(root, target), "rb").read()
        mut_lines = set()
        ln = src_bytes[:start].count(b"\n") + 1
        ln_end = src_bytes[:end].count(b"\n") + 1
        for l in range(ln, ln_end + 1):
            mut_lines.add(l)
        test_specs = _parse_mods(run_b64)
        base = _get_baseline(target, baseline_b64, _parse_mods(baseline_b64))
    except Exception:
        base = None
    _hung_state["v"] = False
    _cur_line_budget = {}
    _cur_base_counts = {}
    if base is not None:
        dur, counts = base
        _cur_base_counts = counts
        _cur_line_budget = {
            l: max(100 * counts.get(l, 0), counts.get(l, 0) + 20000)
            for l in mut_lines
        }
        budget = max(8.0 * dur, dur + 0.25)
        if budget < timeout_secs:
            _arm_timer(budget)
    try:
        res = _run_direct_body(req, mut_lines, test_specs)
    finally:
        _disarm_timer()
    if _hung_state["v"]:
        return (3, "direct: baseline budget exceeded (--timeout %gs)" % timeout_secs)
    return res


def _run_direct_body(req, mut_lines, test_specs):
    """Direct-exec one mutant; return (verdict_code, detail) or None to fall
    back to the pytest path.

    Soundness (gremlins #532): a FRESH _MutatingFinder is installed per
    mutant (the module-level one has a one-shot _done flag and would run
    unmutated code after the first mutant). The mutated module is imported
    through it, then each planned test function is called under a
    sys.settrace canary pinned to the mutant's exact line(s): a verdict is
    only emitted when a line event inside the mutated file fired at the
    mutant's line while inside a test frame. Otherwise fall back, never guess.
    """
    start, end, rep_b64, target, _baseline_b64, _run_b64 = req
    _dbg = os.environ.get("MUTA_WORKER_DEBUG_LOG", "")
    def _logf(reason):
        if _dbg:
            try:
                with open(_dbg, "a") as _f:
                    _f.write("run_direct %d:%d %s\n" % (start, end, reason))
            except OSError:
                pass
    try:
        import importlib
        import io as _io
        import contextlib as _cl
        os.environ["MUTA_TARGET"] = target
        os.environ["MUTA_EDIT"] = "%d:%d:%s" % (start, end, rep_b64)
        purge()
        # fresh finder: only the FIRST import of the target is mutated.
        sys.meta_path.insert(0, muta_plugin._MutatingFinder())
        try:
            mod = importlib.import_module(target_stem(target))
        finally:
            sys.meta_path.remove(sys.meta_path[0])
        if mod is None:
            _logf("mod-none")
            return None
        target_path = os.path.join(root, target)
        target_real = os.path.realpath(target_path)
        # co_filename of the mutated module's code objects: the canary compares
        # against this (see _trace). Compute once per mutant, not per line.
        cf = getattr(mod, "__file__", None)
        if cf is None:
            _logf("no-file")
            return None
        cf = os.path.realpath(cf)
        canary = {"fired": False}
        for tmod_rel, fnames in test_specs:
            tmod_name = tmod_rel[:-3].replace("/", ".") if tmod_rel.endswith(".py") else tmod_rel.replace("/", ".")
            try:
                tmod = importlib.import_module(tmod_name)
            except BaseException as e:
                # import of the test module failed under mutation: the pytest
                # path reports this as a collection error; do not guess.
                _logf("test-import-fail %s %r" % (tmod_name, e))
                return None
            for fname in fnames:
                fn = getattr(tmod, fname, None)
                if fn is None or not callable(fn):
                    _logf("no-fn %s.%s" % (tmod_rel, fname))
                    return None
                fired = {"v": False}

                _line_counts = {}
                _frame_counts = {}
                _growth = {}

                def _trace(frame, event, arg, _fired=fired, _cf=cf, _counts=_line_counts, _frames=_frame_counts, _growth=_growth):
                    if event == "call":
                        return _trace
                    if event == "line":
                        # co_filename is the exact string the mutating finder
                        # produced for the module (same import machinery, same
                        # root), so a direct string compare is safe and avoids
                        # a realpath syscall per line event (~10x cheaper).
                        if frame.f_code.co_filename == _cf:
                            if frame.f_lineno in mut_lines:
                                _fired["v"] = True
                                if _cur_line_budget:
                                    c = _counts.get(frame.f_lineno, 0) + 1
                                    _counts[frame.f_lineno] = c
                                    if c > _cur_line_budget.get(frame.f_lineno, 20000):
                                        _hung_state["v"] = True
                                        raise _HangDetected("line budget")
                                    if c % 64 == 0 and _sample_growth(_growth, frame, c, max(20 * _cur_base_counts.get(frame.f_lineno, 0), 256)):
                                        _hung_state["v"] = True
                                        raise _HangDetected("geometric growth")
                            if not _cur_line_budget:
                                # No baseline: per-frame absolute budget on
                                # mutated-file line events.
                                n = _frames.get(id(frame), 0) + 1
                                if n > _HANG_ABS_BUDGET:
                                    _hung_state["v"] = True
                                    raise _HangDetected("absolute budget")
                                _frames[id(frame)] = n
                    elif event == "return":
                        _frames.pop(id(frame), None)
                    return _trace

                try:
                    with _cl.redirect_stdout(_io.StringIO()), _cl.redirect_stderr(_io.StringIO()):
                        sys.settrace(_trace)
                        try:
                            fn()
                        finally:
                            sys.settrace(None)
                except BaseException as _e:
                    if _hung_state["v"] or isinstance(_e, _HangDetected):
                        return (3, "direct: baseline budget exceeded (--timeout %gs)" % timeout_secs)
                    # test failure under mutation == killed, but only if the
                    # canary proves the mutated line ran.
                    if fired["v"]:
                        return (1, "direct: %s::%s failed (canary fired)" % (tmod_rel, fname))
                    _logf("fail-no-canary %s.%s" % (tmod_rel, fname))
                    return None
                if fired["v"]:
                    canary["fired"] = True
        if not canary["fired"]:
            # mutated line never executed under any planned test: the plan was
            # wrong (or the mutation is unreachable); fall back, never guess.
            _logf("canary-never-fired")
            return None
        return (0, "direct: tests passed (canary fired)")
    except BaseException as e:
        if _hung_state["v"] or isinstance(e, _HangDetected):
            return (3, "direct: baseline budget exceeded (--timeout %gs)" % timeout_secs)
        _logf("exception %r" % (e,))
        return None


def target_stem(target):
    """Dotted module name for a project-relative target path."""
    stem = os.path.basename(target)
    if stem.endswith(".py"):
        stem = stem[:-3]
    d = os.path.dirname(target)
    if d:
        return d.replace(os.sep, ".") + "." + stem
    return stem


def run_pytest(start, end, rep_b64, target, risky=False):
    os.environ["MUTA_TARGET"] = target
    os.environ["MUTA_EDIT"] = "%d:%d:%s" % (start, end, rep_b64)
    purge()
    import io as _io
    import contextlib as _cl
    buf = _io.StringIO()
    t0 = time.time()
    _hung_state["v"] = False
    _htrace = None
    if risky:
        # Loop-body mutant on the pytest path: trace only this mutant and
        # abort a single frame invocation spinning in the mutated file.
        # co_filename is spec.origin, which may be relative or absolute.
        _cf = os.path.join(root, target)
        _cfs = {_cf, target, os.path.realpath(_cf), os.path.abspath(_cf)}
        _frames = {}
        _growth = {}
        _seen = {"max": 0, "cf": None}

        def _htrace(frame, event, arg, _cfs=_cfs, _frames=_frames, _seen=_seen, _growth=_growth):
            if event == "call":
                return _htrace
            if event == "line" and frame.f_code.co_filename in _cfs:
                _seen["cf"] = frame.f_code.co_filename
                n = _frames.get(id(frame), 0) + 1
                if n > _seen["max"]:
                    _seen["max"] = n
                if n > _HANG_ABS_BUDGET:
                    _hung_state["v"] = True
                    raise _HangDetected("pytest absolute budget")
                _frames[id(frame)] = n
                if n % 512 == 0 and _sample_growth(_growth, frame, n, 2048):
                    _hung_state["v"] = True
                    raise _HangDetected("pytest geometric growth")
            elif event == "return":
                _frames.pop(id(frame), None)
            return _htrace

    # Fresh finder per mutant: the module-level one is one-shot (_done) and
    # would run unmutated code for the 2nd+ mutant in this worker.
    finder = muta_plugin._MutatingFinder()
    sys.meta_path.insert(0, finder)
    try:
        with _cl.redirect_stdout(buf), _cl.redirect_stderr(buf):
            if _htrace is not None:
                sys.settrace(_htrace)
            try:
                import pytest
                # --assert=plain: assertion rewriting only improves failure
                # messages, never pass/fail, and its per-import recompilation
                # of every purged test module costs ~50ms on the first
                # pytest.main of a worker. Plain asserts still raise.
                code = int(pytest.main(test_args + ["-p", "no:cacheprovider", "-p", "no:unraisableexception", "--assert=plain", "-q", "--no-header", "-x", "--tb=no"]))
            finally:
                sys.settrace(None)
    except _HangDetected:
        print("OK 3 pytest: hang detected (absolute budget, --timeout %gs)" % timeout_secs, flush=True)
        return 3
    except BaseException as e:
        if _hung_state["v"]:
            print("OK 3 pytest: hang detected (absolute budget, --timeout %gs)" % timeout_secs, flush=True)
            return 3
        print("ERR pytest crashed: %r\n%s" % (e, buf.getvalue()[-1500:]), flush=True)
        return None
    finally:
        try:
            sys.meta_path.remove(sys.meta_path[0])
        except (ValueError, IndexError):
            pass
    if _hung_state["v"]:
        # pytest swallowed the trace exception as a test failure; the
        # budget, not the failure, is the verdict.
        print("OK 3 pytest: hang detected (absolute budget, --timeout %gs)" % timeout_secs, flush=True)
        return 3
    detail = buf.getvalue()
    status = finder.status()
    if status == "not-applied":
        # The target was loaded but the edit never reached the compiler, so
        # whatever the tests did says nothing about the mutant. Never report
        # it as survived (or killed).
        print("ERR " + muta_plugin.NOT_APPLIED, flush=True)
        return None
    if len(detail) > 2048:
        detail = detail[-2048:]
    detail = detail.replace("\n", " | ").replace("\r", "")
    if status == "not-loaded":
        detail = "[" + muta_plugin.NOT_LOADED + "] " + detail
    print("OK %d %s" % (code, detail), flush=True)
    return code


def run_one():
    line = sys.stdin.readline()
    if not line:
        print("BYE", flush=True)
        return None
    line = line.strip()
    if not line:
        return run_one()
    risky = False
    if line.startswith("R "):
        # Loop-body mutant: enable the hang detector on the pytest path.
        risky = True
        line = line[2:]
    try:
        if line.startswith("D "):
            # direct-exec request:
            # D <start>:<end>:<rep_b64>:<target> <baseline_mods_b64> <run_mods_b64>
            head, baseline_b64, run_b64 = line[2:].split(" ", 2)
            fields = head.split(":", 3)
            start = int(fields[0])
            end = int(fields[1])
            rep_b64 = fields[2]
            target = fields[3] if len(fields) > 3 else ""
            res = run_direct((start, end, rep_b64, target, baseline_b64, run_b64))
            if res is None:
                # fallback: full pytest path for this mutant
                if os.environ.get("MUTA_WORKER_DEBUG"):
                    with open(os.environ.get("MUTA_WORKER_DEBUG_LOG", "/dev/null"), "a") as _f:
                        _f.write("fallback %d:%d\n" % (start, end))
                run_pytest(start, end, rep_b64, target, risky)
            else:
                code, detail = res
                if os.environ.get("MUTA_WORKER_DEBUG"):
                    with open(os.environ.get("MUTA_WORKER_DEBUG_LOG", "/dev/null"), "a") as _f:
                        _f.write("direct %d:%d -> %d %s\n" % (start, end, code, detail[:80]))
                print("OK %d %s" % (code, detail), flush=True)
            return None
        fields = line.split(":", 3)
        start_s, end_s, rep_b64 = fields[0], fields[1], fields[2]
        target = fields[3] if len(fields) > 3 else ""
        start = int(start_s)
        end = int(end_s)
        rep = base64.b64decode(rep_b64)
    except Exception as e:
        print("ERR bad request: %r" % (e,), flush=True)
        return None
    run_pytest(start, end, rep_b64, target, risky)
    return None


# Handshake: tells the driver the interpreter is up, so the per-mutant clock
# never counts startup.
print("READY", flush=True)
while True:
    run_one()
"#;

impl Runner {
    fn run_single(&self, m: &Mutant) -> MutantOutcome {
        let env = build_env(&self.root, &self.cfg.hook_dir, m);
        let mut cmd = Command::new(&self.cfg.python);
        cmd.arg("-m")
            .arg("pytest")
            .arg("-p")
            .arg("muta_plugin")
            .arg("-p")
            .arg("no:unraisableexception")
            .arg("--capture=no");
        cmd.args(&self.cfg.test_args);
        cmd.current_dir(&self.root);
        cmd.envs(env);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return MutantOutcome {
                    mutant_id: m.id,
                    path: m.path.to_string(),
                    line: m.line,
                    col: m.col,
                    operator: format!("{:?}", m.operator),
                    verdict: TestVerdict::Error,
                    detail: format!("spawn failed: {e}"),
                };
            }
        };

        let verdict = wait_with_timeout(child, self.cfg.timeout_secs);
        let (code, detail) = verdict;
        if std::env::var("MUTA_DEBUG").is_ok() {
            eprintln!(
                "[muta] mutant {} exit={:?} detail={}",
                m.id,
                code,
                &detail[..detail.len().min(200)]
            );
        }
        let v = match code {
            Some(0) => TestVerdict::Survived,
            Some(1) => TestVerdict::Killed,
            Some(2) => TestVerdict::Error, // internal error / collection error
            Some(3) => TestVerdict::Timeout,
            Some(4) => TestVerdict::Error, // pytest usage error (e.g. plugin not found)
            Some(_) => TestVerdict::Error, // unknown exit code: not a kill
            None => TestVerdict::Timeout,
        };
        MutantOutcome {
            mutant_id: m.id,
            path: m.path.to_string(),
            line: m.line,
            col: m.col,
            operator: format!("{:?}", m.operator),
            verdict: v,
            detail,
        }
    }
}

fn build_env(root: &Path, hook_dir: &Path, m: &Mutant) -> Vec<(String, String)> {
    let mut env = vec![
        ("MUTA_ACTIVE".to_string(), "1".to_string()),
        ("MUTA_TARGET".to_string(), m.path.to_string()),
        (
            "MUTA_EDIT".to_string(),
            format!("{}:{}:{}", m.start, m.end, base64(&m.replacement)),
        ),
        ("MUTA_ROOT".to_string(), root.display().to_string()),
    ];
    if !hook_dir.as_os_str().is_empty() {
        let existing = std::env::var("PYTHONPATH").unwrap_or_default();
        let new = if existing.is_empty() {
            hook_dir.display().to_string()
        } else {
            format!("{}:{}", hook_dir.display(), existing)
        };
        env.push(("PYTHONPATH".to_string(), new));
    }
    env
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Wait for the child, enforcing a timeout. Returns (exit_code, detail).
/// code None = timed out.
fn wait_with_timeout(mut child: std::process::Child, timeout_secs: u64) -> (Option<i32>, String) {
    let start = std::time::Instant::now();
    // Simple polling wait; a production version would use waitpid on unix.
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut detail = String::new();
                if let Some(mut o) = child.stdout.take() {
                    use std::io::Read;
                    let mut s = String::new();
                    let _ = o.read_to_string(&mut s);
                    // keep last 2KB
                    if s.len() > 2048 {
                        let cut = s.len() - 2048;
                        detail.push_str(&s[cut..]);
                    } else {
                        detail.push_str(&s);
                    }
                }
                if let Some(mut e) = child.stderr.take() {
                    use std::io::Read;
                    let mut s = String::new();
                    let _ = e.read_to_string(&mut s);
                    if s.len() > 2048 {
                        let cut = s.len() - 2048;
                        detail.push_str(&s[cut..]);
                    } else {
                        detail.push_str(&s);
                    }
                }
                return (status.code(), detail);
            }
            Ok(None) => {
                if start.elapsed().as_secs() >= timeout_secs {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (Some(3), "timeout".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(e) => return (Some(2), format!("wait error: {e}")),
        }
    }
}

/// Content hash for cache keys.
pub fn content_hash(bytes: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    format!("{:016x}", h.finish())
}

pub fn project_fingerprint(root: &Path, test_args: &[String]) -> String {
    // Hash of test file contents + args; changed tests invalidate the cache.
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut entries: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root.join("tests")) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "py").unwrap_or(false) {
                entries.push(p);
            }
        }
    }
    entries.sort();
    for p in entries {
        if let Ok(bytes) = std::fs::read(&p) {
            p.file_name().unwrap_or_default().hash(&mut h);
            bytes.hash(&mut h);
        }
    }
    for a in test_args {
        a.hash(&mut h);
    }
    format!("{:016x}", h.finish())
}

/// Human-readable exit status of a worker that closed its stdout. Waits
/// briefly: the pipe closes slightly before the process is reapable.
fn exit_desc(child: &mut std::process::Child) -> String {
    for _ in 0..25 {
        match child.try_wait() {
            Ok(Some(status)) => return status.to_string(),
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(e) => return format!("exit status unavailable: {e}"),
        }
    }
    "still running but closed its stdout".to_string()
}
