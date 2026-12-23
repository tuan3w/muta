//! Parallel test execution for mutants.
//!
//! Design goals:
//!  - interpreter and pytest startup are paid once per worker: a few
//!    persistent python processes serve all mutants from one shared queue.
//!  - workers are OS processes (no GIL contention), each driven by a thread.
//!  - a mutant runs only the tests that can notice it (see `select`).
//!  - every mutant verdict is keyed by (file content hash, mutant id, test
//!    config hash) so reruns only execute what changed.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::mutate::Mutant;
use crate::observe::{Event, Observer};
use crate::plan::DirectPlan;
use crate::select::{Baseline, Choice, Selection, Selector};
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
    /// `timeout_secs` is only an upper bound: once the unmutated suite has
    /// been timed, a mutant gets 10x that plus 5s.
    pub adaptive_timeout: bool,
    /// parallel worker processes.
    pub jobs: usize,
    /// extra dirs to prepend to PYTHONPATH (sitecustomize hook location).
    pub hook_dir: PathBuf,
    /// reuse one pytest process for many mutants (persistent worker mode).
    pub worker_mode: bool,
    /// skip pytest for mutants covered by a statically-planned direct test
    /// call (canary-proven; falls back to pytest on any uncertainty).
    pub direct_exec: bool,
    /// on the pytest path, run only the tests that execute the mutated
    /// function (worker mode only; full suite on any uncertainty).
    pub select_tests: bool,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            test_args: vec!["tests".to_string(), "-q".to_string()],
            python: "python3".to_string(),
            timeout_secs: 30,
            adaptive_timeout: false,
            jobs: num_cpus::get(),
            hook_dir: PathBuf::new(),
            worker_mode: false,
            direct_exec: false,
            select_tests: false,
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
}

/// Emit a `MutantFinished` event if anyone is listening.
fn notify_finished(
    obs: &Option<Arc<dyn Observer>>,
    worker: Option<usize>,
    outcome: &MutantOutcome,
    ms: u64,
    direct: bool,
) {
    if let Some(o) = obs {
        o.on_event(&Event::MutantFinished {
            worker,
            outcome,
            ms,
            direct,
        });
    }
}

impl Runner {
    pub fn new(root: impl Into<PathBuf>, cfg: RunConfig) -> Self {
        Self {
            cfg,
            root: root.into(),
            observer: None,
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

    /// Run all mutants in parallel; outcomes are ordered by mutant id.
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
            notify_finished(&self.observer, None, o, 0, false);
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
        let mut outcomes = if self.cfg.worker_mode {
            self.run_worker_mode(mutants, files, &plans)
        } else {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(self.cfg.jobs)
                .build()
                .context("failed to build rayon pool")?;
            pool.install(|| {
                mutants
                    .par_iter()
                    .map(|m| {
                        let t = Instant::now();
                        let o = self.run_single(m);
                        let ms = t.elapsed().as_millis() as u64;
                        notify_finished(&self.observer, None, &o, ms, false);
                        o
                    })
                    .collect()
            })
        };
        outcomes.extend(broken_outcomes);
        outcomes.sort_by_key(|o| o.mutant_id);
        Ok(outcomes)
    }

    /// Persistent-worker mode: a few long-lived python processes serve every
    /// mutant from one shared queue, so interpreter and pytest startup are
    /// paid once per worker and a slow mutant never strands others behind it.
    ///
    /// A worker that outlives `--timeout` on one mutant, or dies, is killed
    /// and respawned, and ONLY the mutant it was running is blamed.
    fn run_worker_mode(
        &self,
        mutants: &[Mutant],
        files: &HashMap<Arc<str>, SourceFile>,
        plans: &HashMap<u64, DirectPlan>,
    ) -> Vec<MutantOutcome> {
        // A worker has a fixed startup cost (~20-40ms) that a handful of
        // direct-exec mutants (~1ms each) do not earn back; a pytest-path
        // mutant always does.
        const MIN_DIRECT_PER_WORKER: usize = 4;
        let direct = mutants.iter().filter(|m| plans.contains_key(&m.id)).count();
        let nworkers = self
            .cfg
            .jobs
            .max(1)
            .min(mutants.len() - direct + direct.div_ceil(MIN_DIRECT_PER_WORKER));
        let selector = self.cfg.select_tests.then(|| Selector::new(mutants, files));
        let pool = Pool {
            mutants,
            plans,
            sched: Scheduler::new(mutants, plans, selector, nworkers),
            spawn: self.worker_spawn(),
            timeout: Duration::from_secs(self.cfg.timeout_secs.max(1)),
            adaptive_timeout: self.cfg.adaptive_timeout,
            observer: &self.observer,
        };
        let results: Vec<WorkerResult> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..nworkers)
                .map(|worker| {
                    let pool = &pool;
                    s.spawn(move || pool.serve(worker))
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        let mut outcomes = Vec::with_capacity(mutants.len());
        let mut gave_up = None;
        for r in results {
            outcomes.extend(r.outcomes);
            gave_up = gave_up.or(r.gave_up);
        }
        if outcomes.len() < mutants.len() {
            // Every worker gave up: no mutant may be silently dropped.
            let detail = gave_up.unwrap_or_else(|| "worker thread missing".into());
            let done: std::collections::HashSet<u64> =
                outcomes.iter().map(|o| o.mutant_id).collect();
            for m in mutants.iter().filter(|m| !done.contains(&m.id)) {
                let o = outcome(m, TestVerdict::Error, detail.clone());
                notify_finished(&self.observer, None, &o, 0, false);
                outcomes.push(o);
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

/// One unit of work for a worker process.
enum Job {
    /// Run `mutants[idx]`, through its direct-exec plan if `direct`.
    Mutant { idx: usize, direct: bool },
    /// Measure the unmutated suite, as a whole.
    Whole,
    /// Measure one test file on its own, in reverse order.
    File { only: String, all: Arc<Vec<String>> },
}

enum Next {
    Job(Job),
    /// Nothing to do until the baselines are in.
    Wait,
    Done,
}

enum Phase {
    /// No baseline measured (yet): too few mutants would profit.
    Idle,
    Measuring,
    /// Selection is final; `None` = the suite does not allow it.
    Ready(Option<Arc<Selection>>),
}

struct SchedState {
    /// Mutants that do not depend on the baselines.
    ready: VecDeque<(usize, bool)>,
    /// Pytest-path mutants that run fewer tests once the baselines are in.
    selectable: VecDeque<usize>,
    phase: Phase,
    whole: Option<Baseline>,
    /// How long the whole unmutated suite took.
    suite_time: Option<Duration>,
    all_files: Arc<Vec<String>>,
    files_todo: Vec<String>,
    files_running: usize,
    per_file: Vec<Baseline>,
}

/// Shared work queue. Loop mutants go first: they are the ones that can hang,
/// and a hang costs least while other work is still pending.
struct Scheduler {
    state: Mutex<SchedState>,
    changed: Condvar,
    selector: Option<Selector>,
    /// Selectable mutants needed to pay for the baselines. Those cost about
    /// two suite runs of wall time, which is what this many full runs cost.
    threshold: usize,
}

impl Scheduler {
    fn new(
        mutants: &[Mutant],
        plans: &HashMap<u64, DirectPlan>,
        selector: Option<Selector>,
        nworkers: usize,
    ) -> Self {
        let threshold = 2 * nworkers;
        let mut order: Vec<usize> = (0..mutants.len()).collect();
        order.sort_by_key(|&i| {
            let m = &mutants[i];
            (!m.in_loop, plans.contains_key(&m.id))
        });
        let (mut selectable, mut ready): (VecDeque<usize>, VecDeque<usize>) =
            order.iter().partition(|&&i| {
                let m = &mutants[i];
                !plans.contains_key(&m.id) && selector.as_ref().is_some_and(|s| s.is_selectable(m))
            });
        if selectable.len() <= threshold {
            selectable.clear();
            ready = order.into();
        }
        Self {
            state: Mutex::new(SchedState {
                ready: ready
                    .into_iter()
                    .map(|i| (i, plans.contains_key(&mutants[i].id)))
                    .collect(),
                selectable,
                phase: Phase::Idle,
                whole: None,
                suite_time: None,
                all_files: Arc::default(),
                files_todo: Vec::new(),
                files_running: 0,
                per_file: Vec::new(),
            }),
            changed: Condvar::new(),
            selector,
            threshold,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SchedState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn next(&self) -> Next {
        let mut guard = self.lock();
        let st = &mut *guard;
        let full = |i: usize| Job::Mutant {
            idx: i,
            direct: false,
        };
        let ready = |st: &mut SchedState| {
            st.ready
                .pop_front()
                .map(|(idx, direct)| Job::Mutant { idx, direct })
        };
        let job = match st.phase {
            Phase::Idle if st.selectable.len() > self.threshold => {
                st.phase = Phase::Measuring;
                Some(Job::Whole)
            }
            Phase::Idle => ready(st).or_else(|| st.selectable.pop_front().map(full)),
            Phase::Measuring => {
                if let Some(only) = st.files_todo.pop() {
                    st.files_running += 1;
                    let all = Arc::clone(&st.all_files);
                    return Next::Job(Job::File { only, all });
                }
                return ready(st).map_or(Next::Wait, Next::Job);
            }
            Phase::Ready(_) => st.selectable.pop_front().map(full).or_else(|| ready(st)),
        };
        job.map_or(Next::Done, Next::Job)
    }

    /// Block until `next` may have something else to say.
    fn wait(&self) {
        let st = self.lock();
        if matches!(st.phase, Phase::Measuring) && st.files_todo.is_empty() && st.ready.is_empty() {
            drop(self.changed.wait(st));
        }
    }

    /// The direct-exec attempt was inconclusive: run it through pytest.
    fn fall_back(&self, idx: usize, m: &Mutant) {
        let mut st = self.lock();
        if self.selector.as_ref().is_some_and(|s| s.is_selectable(m)) {
            st.selectable.push_back(idx);
        } else {
            st.ready.push_front((idx, false));
        }
        self.changed.notify_all();
    }

    /// Hand a job back untouched (its worker could not start).
    fn give_back(&self, job: Job) {
        match job {
            Job::Mutant { idx, direct } => {
                self.lock().ready.push_front((idx, direct));
                self.changed.notify_all();
            }
            Job::Whole | Job::File { .. } => self.measured(&job, None),
        }
    }

    /// Record a baseline and how long it took (`None`: it could not be
    /// measured).
    fn measured(&self, job: &Job, result: Option<(Baseline, Duration)>) {
        let mut st = self.lock();
        let (base, took) = result.unzip();
        if matches!(job, Job::Whole) {
            st.suite_time = took;
        }
        if !matches!(st.phase, Phase::Measuring) {
            return; // another baseline already ruled selection out
        }
        let usable = match (job, base) {
            (_, None) => false,
            (Job::File { .. }, Some(b)) => {
                st.per_file.push(b);
                st.files_running -= 1;
                true
            }
            (_, Some(b)) => {
                st.files_todo = b.files();
                st.all_files = Arc::new(st.files_todo.clone());
                st.whole = Some(b);
                !st.files_todo.is_empty()
            }
        };
        if !usable {
            st.files_todo.clear();
            st.phase = Phase::Ready(None);
        } else if st.files_todo.is_empty() && st.files_running == 0 {
            let selection = match (&self.selector, &st.whole) {
                (Some(s), Some(whole)) => s.resolve(whole, &st.per_file),
                _ => None,
            };
            st.phase = Phase::Ready(selection.map(Arc::new));
        }
        if let Phase::Ready(sel) = &st.phase
            && std::env::var("MUTA_DEBUG").is_ok()
        {
            let state = if sel.is_some() { "on" } else { "off" };
            eprintln!("[muta] test selection: {state}");
        }
        self.changed.notify_all();
    }

    fn suite_time(&self) -> Option<Duration> {
        self.lock().suite_time
    }

    fn choice(&self, m: &Mutant) -> (Choice, Option<Arc<Selection>>) {
        if let Phase::Ready(Some(sel)) = &self.lock().phase
            && let Some(s) = &self.selector
        {
            return (s.choice(m, sel), Some(Arc::clone(sel)));
        }
        (Choice::Full, None)
    }
}

/// A live worker process.
struct Session {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    replies: Receiver<String>,
    stderr: Receiver<String>,
    worker: usize,
    started: Instant,
    /// The test list was sent, so requests may refer to tests by index.
    has_tests: bool,
    warmed: bool,
}

/// Why a worker process did not answer a request.
enum Failure {
    /// The process exited (crash, `os._exit`, OOM kill); carries its status.
    Died(String),
    /// No answer within this time.
    TimedOut(Duration),
}

impl Session {
    fn start(
        spawn: &WorkerSpawn,
        worker: usize,
        attempt: usize,
        timeout: Duration,
        observer: &Option<Arc<dyn Observer>>,
    ) -> std::result::Result<Session, String> {
        let mut child = spawn_worker(spawn).map_err(|e| format!("spawn failed: {e}"))?;
        if let Some(o) = observer {
            o.on_event(&Event::WorkerStarted {
                worker,
                pid: child.id(),
                attempt,
            });
        }
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            unreachable!("spawn_worker pipes all three streams");
        };
        let (rtx, replies) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for_each_line(stdout, |line| rtx.send(line.to_string()).is_ok());
        });
        // stderr: streamed line by line to the observer (tracebacks must be
        // visible while a worker is hung, not only after it dies), and kept
        // (bounded) for MUTA_DEBUG output.
        let (etx, stderr_rx) = std::sync::mpsc::channel::<String>();
        let obs = observer.clone();
        std::thread::spawn(move || {
            let mut all = String::new();
            for_each_line(stderr, |line| {
                if let Some(o) = &obs {
                    o.on_event(&Event::WorkerLog { worker, line });
                }
                if all.len() < 64 * 1024 {
                    all.push_str(line);
                    all.push('\n');
                }
                true
            });
            let _ = etx.send(all);
        });
        let mut session = Session {
            child,
            stdin,
            replies,
            stderr: stderr_rx,
            worker,
            started: Instant::now(),
            has_tests: false,
            warmed: false,
        };
        // Handshake: the worker prints READY once its interpreter is set up,
        // so the per-mutant clock never counts startup.
        let startup = Duration::from_secs(30) + timeout;
        match session.recv(startup) {
            Ok(l) if l == "READY" => Ok(session),
            Ok(other) => Err(format!("unexpected first line from worker: {other:?}")),
            Err(Failure::TimedOut(_)) => {
                Err(format!("worker not ready after {}s", startup.as_secs()))
            }
            Err(Failure::Died(status)) => Err(format!("worker exited during startup ({status})")),
        }
    }

    /// Send without expecting an answer. A dead worker is noticed by `recv`.
    fn send(&mut self, line: &str) {
        let _ = self
            .stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush());
    }

    fn recv(&mut self, timeout: Duration) -> std::result::Result<String, Failure> {
        self.replies.recv_timeout(timeout).map_err(|e| match e {
            RecvTimeoutError::Timeout => Failure::TimedOut(timeout),
            RecvTimeoutError::Disconnected => Failure::Died(exit_desc(&mut self.child)),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::env::var("MUTA_DEBUG").is_ok()
            && let Ok(s) = self.stderr.recv_timeout(Duration::from_millis(200))
        {
            eprintln!(
                "[muta] worker {} stderr ({:.2?}): {}",
                self.worker,
                self.started.elapsed(),
                s.chars().take(500).collect::<String>()
            );
        }
    }
}

/// Feed lines (lossy UTF-8, no terminator) to `f` until EOF or `f` says stop.
fn for_each_line(stream: impl std::io::Read, mut f: impl FnMut(&str) -> bool) {
    let mut r = std::io::BufReader::new(stream);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                if !f(line.trim_end_matches(['\n', '\r'])) {
                    break;
                }
            }
        }
    }
}

struct WorkerResult {
    outcomes: Vec<MutantOutcome>,
    /// Set when this worker's process would not start.
    gave_up: Option<String>,
}

/// Everything the worker threads share.
struct Pool<'a> {
    mutants: &'a [Mutant],
    plans: &'a HashMap<u64, DirectPlan>,
    sched: Scheduler,
    spawn: WorkerSpawn,
    timeout: Duration,
    adaptive_timeout: bool,
    observer: &'a Option<Arc<dyn Observer>>,
}

impl Pool<'_> {
    /// How long one mutant may take.
    fn mutant_timeout(&self) -> Duration {
        match self.sched.suite_time() {
            Some(t) if self.adaptive_timeout => self.timeout.min(t * 10 + Duration::from_secs(5)),
            _ => self.timeout,
        }
    }
    /// One worker thread: take jobs until there are none, (re)starting its
    /// process as needed. Every mutant taken gets exactly one outcome.
    fn serve(&self, worker: usize) -> WorkerResult {
        let mut out: Vec<MutantOutcome> = Vec::new();
        let mut gave_up = None;
        let mut session: Option<Session> = None;
        let mut attempt = 0usize;
        let mut timed_out = false;
        'jobs: loop {
            let next = self.sched.next();
            if matches!(next, Next::Done) {
                break;
            }
            // Start (or restart) the process before looking at the job.
            let mut failures = 0;
            while session.is_none() {
                match Session::start(&self.spawn, worker, attempt, self.timeout, self.observer) {
                    Ok(s) => session = Some(s),
                    Err(why) => {
                        failures += 1;
                        if failures == 2 {
                            // Not the mutant's fault and retrying will not
                            // help; other workers may still take it.
                            if let Next::Job(job) = next {
                                self.sched.give_back(job);
                            }
                            gave_up = Some(format!("worker failed to start twice: {why}"));
                            break 'jobs;
                        }
                    }
                }
                attempt += 1;
            }
            let Some(live) = session.as_mut() else {
                unreachable!("the loop above only ends with a session");
            };
            let job = match next {
                Next::Job(job) => job,
                Next::Wait | Next::Done => {
                    if !live.warmed {
                        // Import pytest while there is nothing else to do.
                        live.send("W\n");
                        live.warmed = true;
                    }
                    self.sched.wait();
                    continue;
                }
            };
            let Job::Mutant { idx, direct } = job else {
                let t = Instant::now();
                let result = self.measure(live, &job).map(|b| (b, t.elapsed()));
                if result.is_none() {
                    session = None;
                }
                self.sched.measured(&job, result);
                continue;
            };
            let m = &self.mutants[idx];
            if let Some(o) = self.observer {
                o.on_event(&Event::MutantStarted { worker, mutant: m });
            }
            let t = Instant::now();
            let o = match self.run_mutant(live, m, direct) {
                Ok(Some(o)) => o,
                Ok(None) => {
                    self.sched.fall_back(idx, m);
                    continue;
                }
                Err(failure) => {
                    session = None;
                    match failure {
                        Failure::Died(status) => outcome(
                            m,
                            TestVerdict::Error,
                            format!(
                                "worker process died while running this mutant ({status}); worker restarted"
                            ),
                        ),
                        Failure::TimedOut(limit) => {
                            timed_out = true;
                            let limit = if limit == self.timeout {
                                format!("--timeout {}s", limit.as_secs())
                            } else {
                                format!(
                                    "{:.1}s (10x the unmutated suite + 5s)",
                                    limit.as_secs_f64()
                                )
                            };
                            let detail =
                                format!("mutant exceeded {limit}; worker killed and restarted");
                            outcome(m, TestVerdict::Timeout, detail)
                        }
                    }
                }
            };
            let ms = t.elapsed().as_millis() as u64;
            notify_finished(self.observer, Some(worker), &o, ms, direct);
            out.push(o);
        }
        if let Some(o) = self.observer {
            o.on_event(&Event::WorkerFinished {
                worker,
                completed: out.len(),
                timed_out,
            });
        }
        WorkerResult {
            outcomes: out,
            gave_up,
        }
    }

    /// `Ok(None)`: direct-exec was inconclusive.
    fn run_mutant(
        &self,
        live: &mut Session,
        m: &Mutant,
        direct: bool,
    ) -> std::result::Result<Option<MutantOutcome>, Failure> {
        let mut request = String::new();
        if !direct {
            let (choice, selection) = self.sched.choice(m);
            match choice {
                Choice::Full => {}
                Choice::Unreached { module_loaded } => {
                    let detail = if module_loaded {
                        "no test executes the mutated function; mutant not exercised"
                    } else {
                        "muta: mutated module never imported by the tests; mutant not exercised"
                    };
                    return Ok(Some(outcome(m, TestVerdict::Survived, detail.into())));
                }
                Choice::Tests(ids) => {
                    if let Some(sel) = selection.filter(|_| !live.has_tests) {
                        live.send(&format!("T {}\n", serde_json::json!(sel.tests)));
                        live.has_tests = true;
                    }
                    let ids: Vec<String> = ids.iter().map(u32::to_string).collect();
                    request = format!("S {} ", ids.join(","));
                }
            }
        }
        let plan = self.plans.get(&m.id).filter(|_| direct);
        request.push_str(&request_line(m, plan));
        live.send(&request);
        let reply = live.recv(self.mutant_timeout())?;
        Ok((reply != "FALLBACK").then(|| parse_worker_resp(m, &reply)))
    }

    fn measure(&self, live: &mut Session, job: &Job) -> Option<Baseline> {
        let (only, all) = match job {
            Job::File { only, all } => (Some(only), Some(all.as_ref())),
            _ => (None, None),
        };
        let targets = self.sched.selector.as_ref()?.target_paths();
        let spec = serde_json::json!({"targets": targets, "only": only, "all": all});
        live.send(&format!("B {spec}\n"));
        // The whole suite may well be slower than one mutant is allowed to
        // be: that is when selection pays off most.
        let reply = live.recv(self.timeout * 10).ok()?;
        match reply.strip_prefix("BASE ") {
            Some(json) => serde_json::from_str(json).ok(),
            None => {
                if std::env::var("MUTA_DEBUG").is_ok() {
                    eprintln!("[muta] baseline unusable: {reply}");
                }
                None
            }
        }
    }
}

fn request_line(m: &Mutant, plan: Option<&DirectPlan>) -> String {
    // An "R " prefix marks a loop-body mutant: the worker enables its
    // hang detector on the pytest path for it.
    let body = match plan {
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
    if m.in_loop { format!("R {body}") } else { body }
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
                return _btrace if frame.f_code.co_filename == cf else None
            if event == "line":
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


def _library_dirs():
    """Where the interpreter's own and installed packages live. A virtualenv
    inside the project is still a library: purging it would re-import pytest
    itself for every mutant, and C extensions cannot be imported twice."""
    import site
    dirs = [os.path.dirname(os.__file__)]
    try:
        dirs += site.getsitepackages()
        dirs.append(site.getusersitepackages())
    except Exception:
        pass
    here = _rp(root) + os.sep
    out = {os.path.realpath(d) + os.sep for d in dirs}
    return tuple(d for d in out if not here.startswith(d))


_library = _library_dirs()
_project_cache = {}


def _in_project(p):
    r = _project_cache.get(p)
    if r is None:
        real = _rp(p) + os.sep
        r = real.startswith(_rp(root) + os.sep) and not real.startswith(_library)
        if len(_project_cache) < 65536:
            _project_cache[p] = r
    return r


def purge():
    for name in list(sys.modules):
        f = getattr(sys.modules.get(name), "__file__", None)
        if f and _in_project(f):
            del sys.modules[name]
    for key in list(sys.path_importer_cache):
        if _in_project(key):
            del sys.path_importer_cache[key]


# --- Test selection (pytest path) ---

class _Coverage:
    """Which test executes which function of the mutation targets.

    `code` is called for every code object that starts running and files its
    first line under the current test (`ctx`; -1 = outside any test)."""

    def __init__(self, targets):
        self._targets = {os.path.realpath(os.path.join(root, t)): t for t in targets}
        self._slots = {}
        self.cov = {}
        self.ctx = -1
        # Set when executions may have been missed.
        self.broken = None
        self._tool = None
        self._profile = None

    def code(self, code):
        fn = code.co_filename
        try:
            slot = self._slots[fn]
        except KeyError:
            t = self._targets.get(os.path.realpath(os.path.join(root, fn)))
            slot = self._slots[fn] = None if t is None else self.cov.setdefault(t, {})
        if slot is None:
            return False
        if code.co_name != "<module>":
            slot.setdefault(code.co_firstlineno, set()).add(self.ctx)
        return True

    def start(self):
        mon = getattr(sys, "monitoring", None)
        if mon is None:
            import threading
            code = self.code

            def _profile(frame, event, arg):
                if event == "call":
                    code(frame.f_code)
            self._profile = _profile
            threading.setprofile(_profile)
            sys.setprofile(_profile)
            return
        for tool in (3, 4):
            if mon.get_tool(tool) is None:
                break
        else:
            self.broken = "no free sys.monitoring tool id"
            return
        mon.use_tool_id(tool, "muta")
        self._tool = tool

        def _started(code, offset, _file=self.code, _disable=mon.DISABLE):
            return None if _file(code) else _disable
        ev = mon.events
        mon.register_callback(tool, ev.PY_START, _started)
        mon.register_callback(tool, ev.PY_RESUME, _started)
        mon.set_events(tool, ev.PY_START | ev.PY_RESUME)

    def check(self):
        """Between tests: is the recorder still installed?"""
        if self._tool is None and sys.getprofile() is not self._profile:
            self.broken = "a test replaced sys.setprofile"

    def stop(self):
        if self._tool is not None:
            mon = sys.monitoring
            mon.set_events(self._tool, 0)
            mon.free_tool_id(self._tool)
        elif getattr(sys, "monitoring", None) is None:
            import threading
            sys.setprofile(None)
            threading.setprofile(None)


_coverage = None
_tests = []


def _before_fork():
    # A forked child runs mutated code this process never sees.
    if _coverage is not None:
        _coverage.broken = "a test forked"


if hasattr(os, "register_at_fork"):
    os.register_at_fork(before=_before_fork)


def _make_plugin(keep=None, skip_files=(), only_file=None, coverage=None):
    """pytest plugin that restricts a run to `keep` (node ids) or `only_file`,
    and records per-test outcomes and coverage for a baseline."""
    import pytest

    class _Plugin:
        # Collection did not find exactly the tests it was asked for.
        mismatch = False

        def __init__(self):
            self.tests = []
            self.outcomes = {}

        def pytest_ignore_collect(self, collection_path):
            if skip_files and _rp(str(collection_path)) in skip_files:
                return True
            return None

        @pytest.hookimpl(trylast=True)
        def pytest_collection_modifyitems(self, items):
            if keep is not None:
                items[:] = [i for i in items if i.nodeid in keep]
                if len(items) != len(keep):
                    self.mismatch = True
                    items[:] = []
            elif only_file is not None:
                items[:] = [i for i in items if _rp(str(i.path)) == only_file]
                items.reverse()

    if coverage is None:
        return _Plugin()

    class _Baseline(_Plugin):
        @pytest.hookimpl(hookwrapper=True, tryfirst=True)
        def pytest_runtest_protocol(self, item):
            coverage.ctx = len(self.tests)
            self.tests.append((item.nodeid, _rp(str(item.path))))
            yield
            coverage.check()
            coverage.ctx = -1

        def pytest_runtest_logreport(self, report):
            self.outcomes.setdefault(report.nodeid, []).append(report.outcome)

    return _Baseline()


def run_baseline(spec):
    """Measure the unmutated suite (or one file of it, in reverse order)."""
    global _coverage
    import json
    import io as _io
    import contextlib as _cl
    import pytest
    if getattr(pytest, "version_tuple", (0,))[0] < 7:
        return "BAD pytest older than 7"
    only = spec["only"]
    skip = {f for f in spec["all"] or () if f != only}
    os.environ.pop("MUTA_TARGET", None)
    os.environ.pop("MUTA_EDIT", None)
    purge()
    cov = _coverage = _Coverage(spec["targets"])
    plugin = _make_plugin(skip_files=skip, only_file=only, coverage=cov)
    buf = _io.StringIO()
    try:
        with _cl.redirect_stdout(buf), _cl.redirect_stderr(buf):
            cov.start()
            try:
                code = int(pytest.main(_pytest_args(), plugins=[plugin]))
            finally:
                cov.stop()
    except BaseException as e:
        return "BAD pytest crashed: %r" % (e,)
    finally:
        _coverage = None
    if code != 0:
        return "BAD unmutated tests exit with %d" % code
    if cov.broken:
        return "BAD " + cov.broken
    return "BASE " + json.dumps({
        "tests": [(n, f, ",".join(plugin.outcomes.get(n, ()))) for n, f in plugin.tests],
        "cov": {
            t: {line: sorted(ctxs) for line, ctxs in lines.items()}
            for t, lines in cov.cov.items()
        },
    })


def _pytest_args():
    # --assert=plain: assertion rewriting only improves failure messages,
    # never pass/fail, and its per-import recompilation of every purged test
    # module costs ~50ms on the first pytest.main of a worker. Plain asserts
    # still raise.
    return test_args + ["-p", "no:cacheprovider", "-p", "no:unraisableexception", "--assert=plain", "-q", "--no-header", "-x", "--tb=no"]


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
                        # Only frames of the mutated file are of interest.
                        # co_filename is the exact string the mutating finder
                        # produced for the module (same import machinery, same
                        # root), so a direct string compare is safe.
                        return _trace if frame.f_code.co_filename == _cf else None
                    if event == "line":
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


def run_pytest(start, end, rep_b64, target, risky=False, tests=None):
    """Run one mutant through pytest: the whole suite, or only `tests`
    (indices into `_tests`)."""
    plugin = None
    if tests is not None:
        chosen = [_tests[i] for i in tests]
        files = {f for _, f in chosen}
        plugin = _make_plugin(
            keep={n for n, _ in chosen},
            skip_files={f for _, f in _tests if f not in files},
        )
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
                return _htrace if frame.f_code.co_filename in _cfs else None
            if event == "line":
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
                code = int(pytest.main(_pytest_args(), plugins=[plugin] if plugin else None))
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
    if plugin is not None and plugin.mismatch:
        # The mutant changed what gets collected: only the full suite can say.
        return run_pytest(start, end, rep_b64, target, risky)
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
    global _tests
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)  # the driver is gone
    line = line.strip()
    if line == "W":
        try:
            import pytest
        except Exception:
            pass  # reported by the first request that needs it
        return None
    if line.startswith("T "):
        import json
        _tests = json.loads(line[2:])
        return None
    if line.startswith("B "):
        import json
        try:
            reply = run_baseline(json.loads(line[2:]))
        except Exception as e:
            reply = "BAD %r" % (e,)
        print(reply.replace("\n", " "), flush=True)
        return None
    tests = None
    if line.startswith("S "):
        # Run only these tests: S <index>,<index>,... <request>
        _, ids, line = line.split(" ", 2)
        tests = [int(i) for i in ids.split(",")]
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
                # inconclusive: the driver re-queues it for the pytest path
                if os.environ.get("MUTA_WORKER_DEBUG"):
                    with open(os.environ.get("MUTA_WORKER_DEBUG_LOG", "/dev/null"), "a") as _f:
                        _f.write("fallback %d:%d\n" % (start, end))
                print("FALLBACK", flush=True)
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
    run_pytest(start, end, rep_b64, target, risky, tests)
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
