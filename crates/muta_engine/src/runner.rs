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
        let syntax_broken: std::collections::HashSet<u64> = if self.cfg.worker_mode {
            crate::plan::syntax_error_mutants(mutants, files)
        } else {
            std::collections::HashSet::new()
        };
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
        let plans = if self.cfg.direct_exec {
            crate::plan::plan_for_mutants(&self.root, mutants, files)
        } else {
            HashMap::new()
        };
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

    /// In-process worker mode: one pytest process serves many mutants by
    /// re-running `pytest.main` in a loop with fresh import state. Planned
    /// mutants are sent as direct-exec requests first (canary-guarded).
    ///
    /// Each worker runs in its own thread: it writes all its requests
    /// upfront (pipelined) and reads responses as they arrive. Workers
    /// thus run truly concurrently — the previous sequential
    /// send-wait-recv per worker serialised everything.
    fn run_worker_mode(
        &self,
        mutants: &[Mutant],
        plans: &HashMap<u64, crate::plan::DirectPlan>,
    ) -> Vec<MutantOutcome> {
        if mutants.is_empty() {
            return Vec::new();
        }
        // Each worker pays a one-time fixed cost: interpreter startup plus the
        // test module's module-level imports (e.g. `import pytest`, ~60-90ms).
        // These fixed costs are paid CONCURRENTLY by all workers and contend
        // for CPU and IO; on small batches, overspawning workers makes the run
        // SLOWER (measured: jobs=8 ~0.14s vs jobs=4 ~0.11s on a 34-mutant dev
        // workload). Cap the worker count so each worker gets a meaningful
        // share of mutants and the concurrent fixed-cost load stays bounded.
        let nworkers = self.cfg.jobs.max(1).min(mutants.len()).min(4);
        let chunk = mutants.len().div_ceil(nworkers).max(1);
        let specs: Vec<&[Mutant]> = mutants.chunks(chunk).collect();
        let worker_base = self.next_worker.fetch_add(specs.len(), Ordering::Relaxed);
        // Spawn all worker processes up front.
        let mut children: Vec<Option<std::process::Child>> = Vec::with_capacity(specs.len());
        for _spec in specs.iter() {
            let env = self.worker_env();
            let mut cmd = Command::new(&self.cfg.python);
            cmd.arg("-c")
                .arg(WORKER_SCRIPT)
                .arg(&self.root)
                .arg(&self.cfg.hook_dir);
            cmd.current_dir(&self.root);
            cmd.envs(env);
            cmd.stdin(Stdio::piped());
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());
            match cmd.spawn() {
                Ok(child) => children.push(Some(child)),
                Err(_e) => children.push(None),
            }
        }
        // Run each worker in its own thread: send all requests, then collect
        // responses. Threads run concurrently so workers execute in parallel.
        let plans_ref = std::sync::Arc::new(plans.clone());
        let cfg = &self.cfg;
        let mut join_handles = Vec::with_capacity(specs.len());
        // We need per-worker result slots; use a channel to avoid unsafe.
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Vec<MutantOutcome>, bool)>();
        for (idx, (spec, hchild)) in specs.iter().copied().zip(children).enumerate() {
            let spec_owned: Vec<Mutant> = spec.to_vec();
            let worker = worker_base + idx;
            let mut child = match hchild {
                Some(c) => c,
                None => {
                    let outs: Vec<MutantOutcome> = spec
                        .iter()
                        .map(|m| {
                            let o = MutantOutcome {
                                mutant_id: m.id,
                                path: m.path.to_string(),
                                line: m.line,
                                col: m.col,
                                operator: format!("{:?}", m.operator),
                                verdict: TestVerdict::Error,
                                detail: "worker spawn failed".into(),
                            };
                            notify_finished(&self.observer, Some(worker), &o, 0, false, None);
                            o
                        })
                        .collect();
                    let _ = tx.send((idx, outs, false));
                    continue;
                }
            };
            if let Some(obs) = &self.observer {
                obs.on_event(&Event::WorkerStarted {
                    worker,
                    pid: child.id(),
                    assigned: spec.len(),
                    first: spec.first(),
                });
            }
            let tx = tx.clone();
            let timeout_secs = cfg.timeout_secs;
            let plans = std::sync::Arc::clone(&plans_ref);
            let observer = self.observer.clone();
            let handle = std::thread::spawn(move || {
                let (out, timed_out) = worker_batch_standalone(
                    &spec_owned,
                    &mut child,
                    timeout_secs,
                    &plans,
                    worker,
                    &observer,
                );
                let _ = tx.send((idx, out, timed_out));
            });
            join_handles.push(handle);
        }
        drop(tx);
        // Collect results in any order, then sort by worker index.
        let mut by_idx: Vec<Option<(Vec<MutantOutcome>, bool)>> =
            (0..specs.len()).map(|_| None).collect();
        for (idx, out, timed_out) in rx.iter() {
            by_idx[idx] = Some((out, timed_out));
        }
        for h in join_handles {
            let _ = h.join();
        }
        let mut outcomes = Vec::with_capacity(mutants.len());
        for (idx, (spec, slot)) in specs.iter().zip(by_idx).enumerate() {
            let worker = worker_base + idx;
            match slot {
                Some((mut out, timed_out)) => {
                    if timed_out {
                        for m in out.len()..spec.len() {
                            let mm = &spec[m];
                            let o = MutantOutcome {
                                mutant_id: mm.id,
                                path: mm.path.to_string(),
                                line: mm.line,
                                col: mm.col,
                                operator: format!("{:?}", mm.operator),
                                verdict: TestVerdict::Timeout,
                                detail: "worker watchdog".into(),
                            };
                            notify_finished(&self.observer, Some(worker), &o, 0, false, None);
                            out.push(o);
                        }
                    }
                    outcomes.extend(out);
                }
                None => {
                    for m in spec.iter() {
                        let o = MutantOutcome {
                            mutant_id: m.id,
                            path: m.path.to_string(),
                            line: m.line,
                            col: m.col,
                            operator: format!("{:?}", m.operator),
                            verdict: TestVerdict::Error,
                            detail: "worker thread missing".into(),
                        };
                        notify_finished(&self.observer, Some(worker), &o, 0, false, None);
                        outcomes.push(o);
                    }
                }
            }
        }
        outcomes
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
            let dbg_path = format!("{}/.muta_worker_dbg.log", self.root.display());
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

/// Standalone worker batch driver: writes all requests for one worker
/// upfront (pipelined), then collects responses. Runs in its own thread.
fn worker_batch_standalone(
    batch: &[Mutant],
    child: &mut std::process::Child,
    timeout_secs: u64,
    plans: &HashMap<u64, crate::plan::DirectPlan>,
    worker: usize,
    observer: &Option<Arc<dyn Observer>>,
) -> (Vec<MutantOutcome>, bool) {
    use std::io::{BufRead, Write};
    let err_outcome = |m: &Mutant, detail: String| MutantOutcome {
        mutant_id: m.id,
        path: m.path.to_string(),
        line: m.line,
        col: m.col,
        operator: format!("{:?}", m.operator),
        verdict: TestVerdict::Error,
        detail,
    };
    let finished = |completed: usize, timed_out: bool| {
        if let Some(o) = observer {
            o.on_event(&Event::WorkerFinished {
                worker,
                completed,
                assigned: batch.len(),
                timed_out,
            });
        }
    };
    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let out: Vec<MutantOutcome> = batch
                .iter()
                .map(|m| {
                    let o = err_outcome(m, "worker stdin missing".into());
                    notify_finished(observer, Some(worker), &o, 0, false, None);
                    o
                })
                .collect();
            finished(0, false);
            return (out, false);
        }
    };
    // stdout: one response line per mutant, read on a dedicated thread.
    let (rtx, rrx) = std::sync::mpsc::channel::<String>();
    if let Some(mut o) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut lines = std::io::BufReader::new(&mut o);
            loop {
                let mut s = String::new();
                match lines.read_line(&mut s) {
                    Ok(0) => break,
                    Ok(_) => {
                        s.pop();
                        if rtx.send(s).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }
    // stderr: streamed line by line to the observer (tracebacks must be
    // visible while a worker is hung, not only after it dies), and kept
    // (bounded) for MUTA_DEBUG output.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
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
            let _ = tx.send(all);
        });
    }
    let start = std::time::Instant::now();
    let per_mutant = std::time::Duration::from_secs(timeout_secs.saturating_mul(4) + 30);
    let budget =
        std::time::Duration::from_secs(timeout_secs.saturating_mul(batch.len() as u64) + 60);
    // Build all request lines first.
    let mut req_lines: Vec<String> = Vec::with_capacity(batch.len());
    for m in batch {
        let line = match plans.get(&m.id) {
            Some(plan) => {
                // Direct-exec request: D <start>:<end>:<rep>:<target> <mods_b64>
                let mut mods = String::new();
                for (trel, fns) in plan.test_modules.iter().zip(plan.test_functions.iter()) {
                    mods.push_str(trel);
                    mods.push('|');
                    mods.push_str(&fns.join(","));
                    mods.push('\n');
                }
                format!(
                    "D {}:{}:{}:{} {}\n",
                    m.start,
                    m.end,
                    base64(&m.replacement),
                    m.path,
                    base64(mods.as_bytes())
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
        req_lines.push(line);
    }
    // PIPELINE: write all requests upfront so the worker processes them
    // back-to-back without waiting for per-mutant round-trips.
    for (pos, line) in req_lines.iter().enumerate() {
        if let Err(e) = stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush()) {
            let detail = format!("worker pipe closed: {e}");
            let mut out: Vec<MutantOutcome> = Vec::new();
            for rest in &batch[pos..] {
                let o = err_outcome(rest, detail.clone());
                notify_finished(observer, Some(worker), &o, 0, false, None);
                out.push(o);
            }
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            finished(0, false);
            return (out, false);
        }
    }
    // Collect responses. Each response has a per-mutant deadline; the
    // batch budget caps the total wait.
    let mut out = Vec::with_capacity(batch.len());
    let mut timed_out = false;
    let mut answered = 0usize;
    let mut last = start;
    for (i, m) in batch.iter().enumerate() {
        let wait = per_mutant.min(budget.saturating_sub(start.elapsed()));
        if wait.is_zero() {
            timed_out = true;
            break;
        }
        let resp = match rrx.recv_timeout(wait) {
            Ok(r) => r,
            Err(e) => {
                if matches!(e, std::sync::mpsc::RecvTimeoutError::Timeout) {
                    timed_out = true;
                } else {
                    // stdout closed: the worker process is gone (crash,
                    // os._exit, OOM kill). Say so, with its exit status, and
                    // blame the mutant it was running; the rest never ran.
                    let status = exit_desc(child);
                    let culprit = format!("{}:{}:{}", m.path, m.line, m.col);
                    for (k, rest) in batch[i..].iter().enumerate() {
                        let detail = if k == 0 {
                            format!("worker process died while running this mutant ({status})")
                        } else {
                            format!("not run: worker died earlier on {culprit} ({status})")
                        };
                        let o = err_outcome(rest, detail);
                        notify_finished(observer, Some(worker), &o, 0, false, None);
                        out.push(o);
                    }
                }
                break;
            }
        };
        let o = parse_worker_resp(m, &resp);
        let now = std::time::Instant::now();
        notify_finished(
            observer,
            Some(worker),
            &o,
            now.duration_since(last).as_millis() as u64,
            plans.contains_key(&m.id),
            batch.get(i + 1),
        );
        last = now;
        out.push(o);
        answered += 1;
    }
    let completed = answered;
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    if std::env::var("MUTA_DEBUG").is_ok()
        && let Ok(s) = rx.recv_timeout(std::time::Duration::from_millis(200))
    {
        eprintln!(
            "[muta] worker stderr ({:.2?}): {}",
            start.elapsed(),
            &s[..s.len().min(500)]
        );
    }
    finished(completed, timed_out);
    (out, timed_out)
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
    rootreal = _rp(root) + os.sep
    for name in list(sys.modules):
        mod = sys.modules.get(name)
        f = getattr(mod, "__file__", None)
        if f:
            if _rp(f).startswith(rootreal):
                del sys.modules[name]
    rootreal2 = _rp(root)
    for name in list(sys.modules):
        mod = sys.modules.get(name)
        f = getattr(mod, "__file__", None)
        if f:
            if _rp(f) == rootreal2:
                del sys.modules[name]
    rootreal3 = _rp(root)
    for key in list(sys.path_importer_cache):
        if _rp(key).startswith(rootreal3):
            del sys.path_importer_cache[key]


def run_direct(req):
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
    start, end, rep_b64, target, mods_b64 = req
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
        # mutant line(s): the edit spans [start, end); map to line numbers.
        src_bytes = open(os.path.join(root, target), "rb").read()
        mut_lines = set()
        ln = src_bytes[:start].count(b"\n") + 1
        ln_end = src_bytes[:end].count(b"\n") + 1
        for l in range(ln, ln_end + 1):
            mut_lines.add(l)
        test_specs = []
        for _ln in base64.b64decode(mods_b64).decode().splitlines():
            if not _ln or "|" not in _ln:
                continue
            _trel, _fnames = _ln.split("|", 1)
            test_specs.append((_trel, _fnames.split(",") if _fnames else []))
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

                def _trace(frame, event, arg, _fired=fired, _cf=cf):
                    if event == "call":
                        return _trace
                    if event == "line":
                        # co_filename is the exact string the mutating finder
                        # produced for the module (same import machinery, same
                        # root), so a direct string compare is safe and avoids
                        # a realpath syscall per line event (~10x cheaper).
                        if frame.f_code.co_filename == _cf and frame.f_lineno in mut_lines:
                            _fired["v"] = True
                    return _trace

                try:
                    with _cl.redirect_stdout(_io.StringIO()), _cl.redirect_stderr(_io.StringIO()):
                        sys.settrace(_trace)
                        try:
                            fn()
                        finally:
                            sys.settrace(None)
                except BaseException:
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


def run_pytest(start, end, rep_b64, target):
    os.environ["MUTA_TARGET"] = target
    os.environ["MUTA_EDIT"] = "%d:%d:%s" % (start, end, rep_b64)
    purge()
    import io as _io
    import contextlib as _cl
    buf = _io.StringIO()
    t0 = time.time()
    # Fresh finder per mutant: the module-level one is one-shot (_done) and
    # would run unmutated code for the 2nd+ mutant in this worker.
    finder = muta_plugin._MutatingFinder()
    sys.meta_path.insert(0, finder)
    try:
        with _cl.redirect_stdout(buf), _cl.redirect_stderr(buf):
            import pytest
            code = int(pytest.main(test_args + ["-p", "no:cacheprovider", "-p", "no:unraisableexception", "-q", "--no-header", "-x", "--tb=no"]))
    except BaseException as e:
        print("ERR pytest crashed: %r\n%s" % (e, buf.getvalue()[-1500:]), flush=True)
        return None
    finally:
        try:
            sys.meta_path.remove(sys.meta_path[0])
        except (ValueError, IndexError):
            pass
    secs = time.time() - t0
    if secs > timeout_secs * 4 + 30:
        print("ERR mutant exceeded global time budget (%.1fs)" % secs, flush=True)
        return None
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
    try:
        if line.startswith("D "):
            # direct-exec request: D <start>:<end>:<rep_b64>:<target> <mods_b64>
            head, mods_b64 = line[2:].split(" ", 1)
            fields = head.split(":", 3)
            start = int(fields[0])
            end = int(fields[1])
            rep_b64 = fields[2]
            target = fields[3] if len(fields) > 3 else ""
            res = run_direct((start, end, rep_b64, target, mods_b64))
            if res is None:
                # fallback: full pytest path for this mutant
                if os.environ.get("MUTA_WORKER_DEBUG"):
                    with open(os.environ.get("MUTA_WORKER_DEBUG_LOG", "/dev/null"), "a") as _f:
                        _f.write("fallback %d:%d\n" % (start, end))
                run_pytest(start, end, rep_b64, target)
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
    run_pytest(start, end, rep_b64, target)
    return None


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
