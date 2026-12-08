//! Run observability: what a `muta run` is doing, at any moment, for a human
//! or an agent that is not attached to the process.
//!
//! Everything lives under `<root>/.muta/run/` and is rewritten per run:
//!
//! * `status.json`: atomic snapshot (phase, counts, rate/eta, per-worker
//!   state, warnings), refreshed twice a second
//! * `events.ndjson`: append-only ledger, one line per mutant verdict, plus
//!   phase / plan / worker lifecycle events
//! * `workers/worker-N.log`: each worker's stderr, as it is written
//!
//! `muta status` and `muta events` are thin readers over those files; they
//! also work from another process while the run is in flight, and after it
//! crashed.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use muta_engine::observe::{Event, Observer};
use muta_engine::runner::{MutantOutcome, TestVerdict};
use parking_lot::Mutex;
use serde_json::{Value, json};

/// Where live progress goes on stderr.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProgressMode {
    /// Redrawn single line on a terminal; one plain line every few seconds
    /// otherwise (so piped output and agent logs stay readable).
    Auto,
    /// One compact JSON status object per second (same shape as
    /// `.muta/run/status.json`). Lines start with `{`.
    Json,
    /// Nothing (files under `.muta/run/` are still written).
    Off,
}

const REL_DIR: &str = ".muta/run";
const PLAIN_INTERVAL: Duration = Duration::from_secs(5);
const MAX_DETAIL: usize = 2000;
const RECENT: usize = 10;
const SLOWEST: usize = 5;

pub fn run_dir(root: &Path) -> PathBuf {
    root.join(".muta").join("run")
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn verdict_str(v: &TestVerdict) -> &'static str {
    match v {
        TestVerdict::Killed => "killed",
        TestVerdict::Survived => "survived",
        TestVerdict::Timeout => "timeout",
        TestVerdict::Error => "error",
    }
}

fn verdict_idx(v: &TestVerdict) -> usize {
    match v {
        TestVerdict::Killed => 0,
        TestVerdict::Survived => 1,
        TestVerdict::Timeout => 2,
        TestVerdict::Error => 3,
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

struct Worker {
    pid: u32,
    assigned: usize,
    done: usize,
    running: bool,
    timed_out: bool,
    /// Mutant the worker is executing right now ("path:line:col").
    current: Option<String>,
    current_since: Instant,
    /// Last time the worker produced a verdict (or started).
    last_progress: Instant,
    last_log: Option<String>,
    log_lines: usize,
    /// Times the worker process was killed and respawned (timeout or death).
    restarts: usize,
}

struct State {
    phase: &'static str,
    run: &'static str,
    total: usize,
    cached: usize,
    executed: usize,
    /// killed, survived, timeout, error
    counts: [usize; 4],
    plan: Option<Value>,
    exec_started: Option<Instant>,
    workers: BTreeMap<usize, Worker>,
    recent: VecDeque<Value>,
    slowest: Vec<Value>,
    error: Option<String>,
    result: Option<Value>,
    last_plain: Instant,
}

pub struct RunObserver {
    dir: PathBuf,
    started: Instant,
    started_unix: u64,
    timeout_secs: u64,
    mode: ProgressMode,
    tty: bool,
    state: Mutex<State>,
    events: Mutex<File>,
    logs: Mutex<HashMap<usize, File>>,
    status_lock: Mutex<()>,
    stop: AtomicBool,
    heartbeat: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl RunObserver {
    /// Start observing a run: resets `.muta/run/`, writes the first status
    /// snapshot and starts the heartbeat thread.
    pub fn start(root: &Path, timeout_secs: u64, mode: ProgressMode) -> Result<Arc<Self>> {
        let dir = run_dir(root);
        if dir.exists() {
            fs::remove_dir_all(&dir).with_context(|| format!("clearing {}", dir.display()))?;
        }
        fs::create_dir_all(dir.join("workers"))
            .with_context(|| format!("creating {}", dir.display()))?;
        let events = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("events.ndjson"))
            .context("opening events.ndjson")?;
        let obs = Arc::new(Self {
            dir,
            started: Instant::now(),
            started_unix: now_unix_ms() / 1000,
            timeout_secs,
            mode,
            tty: std::io::stderr().is_terminal(),
            state: Mutex::new(State {
                phase: "generate",
                run: "running",
                total: 0,
                cached: 0,
                executed: 0,
                counts: [0; 4],
                plan: None,
                exec_started: None,
                workers: BTreeMap::new(),
                recent: VecDeque::new(),
                slowest: Vec::new(),
                error: None,
                result: None,
                last_plain: Instant::now(),
            }),
            events: Mutex::new(events),
            logs: Mutex::new(HashMap::new()),
            status_lock: Mutex::new(()),
            stop: AtomicBool::new(false),
            heartbeat: Mutex::new(None),
        });
        obs.log_event(json!({"ev": "run_start", "pid": std::process::id()}));
        obs.write_status();
        let me = Arc::clone(&obs);
        let handle = std::thread::spawn(move || {
            let mut tick = 0u64;
            loop {
                for _ in 0..5 {
                    if me.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                tick += 1;
                me.tick(tick);
            }
        });
        *obs.heartbeat.lock() = Some(handle);
        Ok(obs)
    }

    pub fn phase(&self, name: &'static str) {
        self.state.lock().phase = name;
        self.log_event(json!({"ev": "phase", "phase": name}));
        self.write_status();
    }

    /// Total mutants this run will account for (cached + executed).
    pub fn set_total(&self, total: usize) {
        self.state.lock().total = total;
    }

    /// A verdict served from the cache.
    pub fn cached(&self, o: &MutantOutcome) {
        {
            let mut st = self.state.lock();
            st.cached += 1;
            st.counts[verdict_idx(&o.verdict)] += 1;
        }
        self.log_event(mutant_event(o, 0, None, false, true));
    }

    pub fn finish(&self, report: &Value) {
        self.stop_heartbeat();
        {
            let mut st = self.state.lock();
            st.run = "finished";
            st.phase = "done";
            st.result = Some(json!({
                "total": report["total"],
                "killed": report["killed"],
                "survived": report["survived"],
                "timeout": report["timeout"],
                "error": report["error"],
                "score": report["score"],
            }));
        }
        self.log_event(json!({"ev": "run_end", "state": "finished", "score": report["score"]}));
        self.write_status();
        self.print_final();
    }

    pub fn fail(&self, msg: &str) {
        self.stop_heartbeat();
        {
            let mut st = self.state.lock();
            st.run = "failed";
            st.error = Some(msg.to_string());
        }
        self.log_event(json!({"ev": "run_end", "state": "failed", "error": msg}));
        self.write_status();
        self.print_final();
    }

    fn stop_heartbeat(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.heartbeat.lock().take() {
            let _ = h.join();
        }
    }

    fn log_event(&self, mut v: Value) {
        v["t"] = json!(now_unix_ms());
        let mut line = v.to_string();
        line.push('\n');
        // Observability must never fail the run.
        let _ = self.events.lock().write_all(line.as_bytes());
    }

    fn write_status(&self) {
        let _guard = self.status_lock.lock();
        let snap = {
            let st = self.state.lock();
            self.snapshot(&st)
        };
        let tmp = self.dir.join("status.json.tmp");
        let dst = self.dir.join("status.json");
        if fs::write(&tmp, serde_json::to_vec_pretty(&snap).unwrap_or_default()).is_ok() {
            let _ = fs::rename(&tmp, &dst);
        }
    }

    fn snapshot(&self, st: &State) -> Value {
        let now = Instant::now();
        let done = st.cached + st.executed;
        let (rate, eta) = match st.exec_started {
            Some(t0) if st.executed > 0 => {
                let rate = st.executed as f64 / t0.elapsed().as_secs_f64().max(0.001);
                let remaining = st.total.saturating_sub(done);
                (Some(round1(rate)), Some(round1(remaining as f64 / rate)))
            }
            _ => (None, None),
        };
        // A worker that has produced no verdict for longer than the mutant
        // timeout is hung or crawling; surface it instead of waiting for the
        // (much longer) watchdog.
        let stall_after = self.timeout_secs.max(10) as f64;
        let mut warnings: Vec<String> = Vec::new();
        let workers: Vec<Value> = st
            .workers
            .iter()
            .map(|(id, w)| {
                let idle = now.duration_since(w.last_progress).as_secs_f64();
                if w.running && idle > stall_after {
                    warnings.push(format!(
                        "worker {id}: no verdict for {idle:.0}s while on {} (see {REL_DIR}/workers/worker-{id}.log)",
                        w.current.as_deref().unwrap_or("?")
                    ));
                }
                if w.timed_out {
                    warnings.push(format!(
                        "worker {id}: stopped answering; remaining mutants marked timeout"
                    ));
                }
                json!({
                    "id": id,
                    "pid": w.pid,
                    "restarts": w.restarts,
                    "state": if w.running { "running" } else { "exited" },
                    "assigned": w.assigned,
                    "done": w.done,
                    "current": w.current,
                    "current_secs": w.current.as_ref()
                        .map(|_| round1(now.duration_since(w.current_since).as_secs_f64())),
                    "idle_secs": round1(idle),
                    "last_stderr": w.last_log,
                    "stderr_lines": w.log_lines,
                    "log": format!("{REL_DIR}/workers/worker-{id}.log"),
                })
            })
            .collect();
        json!({
            "schema": 1,
            "state": st.run,
            "phase": st.phase,
            "pid": std::process::id(),
            "started_at": self.started_unix,
            "updated_at": now_unix_ms() / 1000,
            "elapsed_secs": round1(self.started.elapsed().as_secs_f64()),
            "total": st.total,
            "done": done,
            "cached": st.cached,
            "counts": {
                "killed": st.counts[0],
                "survived": st.counts[1],
                "timeout": st.counts[2],
                "error": st.counts[3],
            },
            "rate_per_sec": rate,
            "eta_secs": eta,
            "plan": st.plan,
            "workers": workers,
            "warnings": warnings,
            "recent": st.recent,
            "slowest": st.slowest,
            "error": st.error,
            "result": st.result,
            "files": {
                "events": format!("{REL_DIR}/events.ndjson"),
                "workers": format!("{REL_DIR}/workers/"),
                "report": ".muta/report.json",
            },
        })
    }

    fn line(&self, st: &State) -> String {
        let done = st.cached + st.executed;
        let pct = if st.total == 0 {
            0.0
        } else {
            done as f64 * 100.0 / st.total as f64
        };
        let mut s = format!(
            "[muta] {} {done}/{} ({pct:.0}%) killed={} survived={} timeout={} error={}",
            st.phase, st.total, st.counts[0], st.counts[1], st.counts[2], st.counts[3]
        );
        if st.cached > 0 {
            s.push_str(&format!(" cached={}", st.cached));
        }
        if let Some(t0) = st.exec_started
            && st.executed > 0
        {
            let rate = st.executed as f64 / t0.elapsed().as_secs_f64().max(0.001);
            let remaining = st.total.saturating_sub(done);
            s.push_str(&format!(
                " | {rate:.1}/s eta {:.0}s",
                remaining as f64 / rate
            ));
        }
        let active = st.workers.values().filter(|w| w.running).count();
        if active > 0 {
            s.push_str(&format!(" | workers {active}"));
        }
        let snap_warn = self.snapshot(st)["warnings"]
            .as_array()
            .and_then(|a| a.first().cloned());
        if let Some(w) = snap_warn {
            s.push_str(&format!(" | WARN {}", w.as_str().unwrap_or("")));
        }
        s
    }

    fn tick(&self, tick: u64) {
        self.write_status();
        match self.mode {
            ProgressMode::Off => {}
            ProgressMode::Json => {
                if tick.is_multiple_of(2) {
                    let snap = {
                        let st = self.state.lock();
                        self.snapshot(&st)
                    };
                    eprintln!("{snap}");
                }
            }
            ProgressMode::Auto => {
                let mut st = self.state.lock();
                if self.tty {
                    eprint!("\r\x1b[2K{}", self.line(&st));
                    let _ = std::io::stderr().flush();
                } else if st.phase == "run" && st.last_plain.elapsed() >= PLAIN_INTERVAL {
                    st.last_plain = Instant::now();
                    eprintln!("{}", self.line(&st));
                }
            }
        }
    }

    fn print_final(&self) {
        match self.mode {
            ProgressMode::Off => {}
            ProgressMode::Json => {
                let snap = {
                    let st = self.state.lock();
                    self.snapshot(&st)
                };
                eprintln!("{snap}");
            }
            ProgressMode::Auto => {
                if self.tty {
                    eprint!("\r\x1b[2K");
                    let _ = std::io::stderr().flush();
                } else {
                    let st = self.state.lock();
                    eprintln!("{}", self.line(&st));
                }
            }
        }
    }

    fn append_worker_log(&self, worker: usize, line: &str) {
        let mut logs = self.logs.lock();
        let file = match logs.entry(worker) {
            std::collections::hash_map::Entry::Occupied(e) => Some(e.into_mut()),
            std::collections::hash_map::Entry::Vacant(e) => {
                let path = self
                    .dir
                    .join("workers")
                    .join(format!("worker-{worker}.log"));
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .ok()
                    .map(|f| e.insert(f))
            }
        };
        if let Some(f) = file {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn mutant_event(
    o: &MutantOutcome,
    ms: u64,
    worker: Option<usize>,
    direct: bool,
    cached: bool,
) -> Value {
    json!({
        "ev": "mutant",
        "id": o.mutant_id,
        "path": o.path,
        "line": o.line,
        "col": o.col,
        "operator": o.operator,
        "verdict": verdict_str(&o.verdict),
        "detail": truncate(&o.detail, MAX_DETAIL),
        "ms": ms,
        "worker": worker,
        "direct": direct,
        "cached": cached,
    })
}

fn loc(m: &muta_engine::mutate::Mutant) -> String {
    format!("{}:{}:{}", m.path, m.line, m.col)
}

impl Observer for RunObserver {
    fn on_event(&self, ev: &Event<'_>) {
        match ev {
            Event::Planned {
                total,
                direct,
                pytest,
                syntax_skipped,
            } => {
                let plan = json!({
                    "total": total,
                    "direct_exec": direct,
                    "pytest": pytest,
                    "syntax_skipped": syntax_skipped,
                });
                {
                    let mut st = self.state.lock();
                    st.plan = Some(plan.clone());
                    st.exec_started = Some(Instant::now());
                }
                let mut e = plan;
                e["ev"] = json!("plan");
                self.log_event(e);
            }
            Event::WorkerStarted {
                worker,
                pid,
                assigned,
                attempt,
                first,
            } => {
                let now = Instant::now();
                {
                    let mut st = self.state.lock();
                    match st.workers.get_mut(worker) {
                        // Respawn: same logical worker, new process; keep its
                        // tallies.
                        Some(w) if *attempt > 0 => {
                            w.pid = *pid;
                            w.running = true;
                            w.restarts += 1;
                            w.current = first.map(loc);
                            w.current_since = now;
                            w.last_progress = now;
                        }
                        _ => {
                            st.workers.insert(
                                *worker,
                                Worker {
                                    pid: *pid,
                                    assigned: *assigned,
                                    done: 0,
                                    running: true,
                                    timed_out: false,
                                    current: first.map(loc),
                                    current_since: now,
                                    last_progress: now,
                                    last_log: None,
                                    log_lines: 0,
                                    restarts: 0,
                                },
                            );
                        }
                    }
                }
                self.log_event(json!({
                    "ev": "worker_start", "worker": worker, "pid": pid,
                    "assigned": assigned, "attempt": attempt,
                }));
            }
            Event::MutantFinished {
                worker,
                outcome,
                ms,
                direct,
                next,
            } => {
                {
                    let mut st = self.state.lock();
                    st.executed += 1;
                    st.counts[verdict_idx(&outcome.verdict)] += 1;
                    let brief = json!({
                        "loc": format!("{}:{}:{}", outcome.path, outcome.line, outcome.col),
                        "operator": outcome.operator,
                        "verdict": verdict_str(&outcome.verdict),
                        "ms": ms,
                        "worker": worker,
                    });
                    if st.recent.len() == RECENT {
                        st.recent.pop_front();
                    }
                    st.recent.push_back(brief.clone());
                    st.slowest.push(brief);
                    st.slowest
                        .sort_by_key(|v| std::cmp::Reverse(v["ms"].as_u64().unwrap_or(0)));
                    st.slowest.truncate(SLOWEST);
                    if let Some(w) = worker.and_then(|id| st.workers.get_mut(&id)) {
                        let now = Instant::now();
                        w.done += 1;
                        w.last_progress = now;
                        w.current = next.map(loc);
                        w.current_since = now;
                    }
                }
                self.log_event(mutant_event(outcome, *ms, *worker, *direct, false));
            }
            Event::WorkerLog { worker, line } => {
                self.append_worker_log(*worker, line);
                if let Some(w) = self.state.lock().workers.get_mut(worker) {
                    w.log_lines += 1;
                    w.last_log = Some(truncate(line, 300));
                }
            }
            Event::WorkerFinished {
                worker,
                completed,
                assigned,
                timed_out,
            } => {
                if let Some(w) = self.state.lock().workers.get_mut(worker) {
                    w.running = false;
                    w.timed_out = *timed_out;
                    w.current = None;
                }
                self.log_event(json!({
                    "ev": "worker_end", "worker": worker, "completed": completed,
                    "assigned": assigned, "timed_out": timed_out,
                }));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Readers: `muta status`, `muta events`
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(true)
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

/// Load `status.json` and correct it for liveness: a run recorded as
/// "running" whose process is gone crashed (or was killed), and a live one
/// whose snapshot stopped refreshing is wedged.
fn load_status(root: &Path) -> Result<Value> {
    let path = run_dir(root).join("status.json");
    let bytes = fs::read(&path)
        .with_context(|| format!("no run found at {}; run `muta run` first", path.display()))?;
    let mut v: Value = serde_json::from_slice(&bytes).context("status.json is not valid JSON")?;
    let now = now_unix_ms() / 1000;
    let stale = now.saturating_sub(v["updated_at"].as_u64().unwrap_or(now));
    v["stale_secs"] = json!(stale);
    if v["state"] == "running" {
        let pid = v["pid"].as_u64().unwrap_or(0) as u32;
        let alive = pid_alive(pid);
        v["pid_alive"] = json!(alive);
        let mut warnings = v["warnings"].as_array().cloned().unwrap_or_default();
        if !alive {
            v["state"] = json!("crashed");
            warnings.push(json!(format!(
                "run process (pid {pid}) is gone but never finished; last update {stale}s ago. \
                 Check {REL_DIR}/workers/*.log and the last lines of {REL_DIR}/events.ndjson"
            )));
        } else if stale > 5 {
            warnings.push(json!(format!(
                "status not refreshed for {stale}s although pid {pid} is alive: run is wedged"
            )));
        }
        v["warnings"] = Value::Array(warnings);
    }
    Ok(v)
}

pub fn status(root: &Path, json_only: bool) -> Result<()> {
    let v = load_status(root)?;
    if json_only {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let u = |k: &str| v[k].as_u64().unwrap_or(0);
    let c = |k: &str| v["counts"][k].as_u64().unwrap_or(0);
    println!(
        "state {}  phase {}  pid {}  elapsed {:.1}s  (updated {}s ago)",
        v["state"].as_str().unwrap_or("?"),
        v["phase"].as_str().unwrap_or("?"),
        u("pid"),
        v["elapsed_secs"].as_f64().unwrap_or(0.0),
        u("stale_secs"),
    );
    let (total, done) = (u("total"), u("done"));
    let pct = if total == 0 {
        0.0
    } else {
        done as f64 * 100.0 / total as f64
    };
    println!(
        "progress {done}/{total} ({pct:.0}%)  killed {}  survived {}  timeout {}  error {}  cached {}",
        c("killed"),
        c("survived"),
        c("timeout"),
        c("error"),
        u("cached"),
    );
    if let Some(r) = v["rate_per_sec"].as_f64() {
        println!(
            "speed {r:.1}/s  eta {:.0}s",
            v["eta_secs"].as_f64().unwrap_or(0.0)
        );
    }
    if v["plan"].is_object() {
        println!(
            "plan direct-exec {}  pytest {}  syntax-skipped {}",
            v["plan"]["direct_exec"], v["plan"]["pytest"], v["plan"]["syntax_skipped"]
        );
    }
    if let Some(ws) = v["workers"].as_array().filter(|w| !w.is_empty()) {
        println!("workers");
        for w in ws {
            let cur = match w["current"].as_str() {
                Some(c) => format!(
                    "on {c} for {:.1}s",
                    w["current_secs"].as_f64().unwrap_or(0.0)
                ),
                None => "idle".to_string(),
            };
            println!(
                "  #{} pid {} {} {}/{}  {cur}  last verdict {:.1}s ago  stderr {} lines",
                w["id"],
                w["pid"],
                w["state"].as_str().unwrap_or("?"),
                w["done"],
                w["assigned"],
                w["idle_secs"].as_f64().unwrap_or(0.0),
                w["stderr_lines"],
            );
            if let Some(l) = w["last_stderr"].as_str() {
                println!("     stderr: {l}");
            }
        }
    }
    if let Some(ws) = v["warnings"].as_array().filter(|w| !w.is_empty()) {
        println!("warnings");
        for w in ws {
            println!("  ! {}", w.as_str().unwrap_or(""));
        }
    }
    if let Some(e) = v["error"].as_str() {
        println!("error {e}");
    }
    if let Some(r) = v["recent"].as_array().filter(|r| !r.is_empty()) {
        println!("recent");
        for m in r.iter().rev().take(5) {
            println!(
                "  {:<9} {:<28} {:<14} {}ms",
                m["verdict"].as_str().unwrap_or("?"),
                m["loc"].as_str().unwrap_or("?"),
                m["operator"].as_str().unwrap_or("?"),
                m["ms"]
            );
        }
    }
    println!("files  {REL_DIR}/events.ndjson  {REL_DIR}/workers/  (muta events --help)");
    Ok(())
}

/// Print the last `tail` lines of the event ledger (raw NDJSON), optionally
/// restricted to mutant events with one verdict.
pub fn events(root: &Path, tail: usize, verdict: Option<&str>, ev: Option<&str>) -> Result<()> {
    let path = run_dir(root).join("events.ndjson");
    let text = fs::read_to_string(&path)
        .with_context(|| format!("no events at {}; run `muta run` first", path.display()))?;
    if let Some(v) = verdict
        && !matches!(v, "killed" | "survived" | "timeout" | "error")
    {
        bail!("unknown verdict {v:?} (killed|survived|timeout|error)");
    }
    let keep: Vec<&str> = text
        .lines()
        .filter(|l| {
            if verdict.is_none() && ev.is_none() {
                return true;
            }
            let Ok(j) = serde_json::from_str::<Value>(l) else {
                return false;
            };
            if let Some(e) = ev
                && j["ev"] != e
            {
                return false;
            }
            if let Some(v) = verdict
                && !(j["ev"] == "mutant" && j["verdict"] == v)
            {
                return false;
            }
            true
        })
        .collect();
    let skip = keep.len().saturating_sub(tail);
    for l in &keep[skip..] {
        println!("{l}");
    }
    Ok(())
}
