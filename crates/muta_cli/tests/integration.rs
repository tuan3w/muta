//! Integration tests for the muta engine: verdict correctness, cache
//! stability, and regression tests for the soundness bugs found during
//! development (each one silently corrupted verdicts before its fix).
//!
//! Run with: cargo test -p muta_cli --test integration -- --test-threads=1
//! Requires: a Python interpreter with pytest on PATH or via MUTA_PYTHON env.
use std::path::{Path, PathBuf};
use std::process::Command;

fn muta_bin() -> PathBuf {
    // cargo sets CARGO_BIN_EXE_<name> for integration tests of the same package
    PathBuf::from(env!("CARGO_BIN_EXE_muta"))
}

fn hook_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("hook")
}

fn python() -> String {
    std::env::var("MUTA_PYTHON").unwrap_or_else(|_| "python3".to_string())
}

fn pytest_available() -> bool {
    Command::new(python())
        .args(["-m", "pytest", "--version"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

struct Proj(tempfile::TempDir);

impl Proj {
    fn new(files: &[(&str, &str)]) -> Proj {
        let dir = tempfile::TempDir::new().unwrap();
        for (name, content) in files {
            let p = dir.path().join(name);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, content).unwrap();
        }
        Proj(dir)
    }
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn run(&self, extra: &[&str]) -> serde_json::Value {
        let mut cmd = Command::new(muta_bin());
        cmd.arg("run")
            .arg("--root")
            .arg(self.path())
            .arg("--tests")
            .arg(".")
            .arg("--python")
            .arg(python())
            .arg("--hook-dir")
            .arg(hook_dir())
            .args(extra);
        let out = cmd.output().expect("muta run failed to spawn");
        assert!(
            out.status.success(),
            "muta run failed: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        let report = self.path().join(".muta").join("report.json");
        serde_json::from_str(&std::fs::read_to_string(report).expect("no report.json")).unwrap()
    }
}

fn require_pytest() {
    if !pytest_available() {
        eprintln!("SKIP: pytest not available for {}", python());
    }
}

/// Weak tests: mutations must SURVIVE (score low). A tool that kills mutants
/// under weak tests is running the wrong code or over-mutating.
#[test]
fn weak_tests_leave_mutants_alive() {
    require_pytest();
    let p = Proj::new(&[
        (
            "calc.py",
            "def add(a, b):\n    return a + b\n\ndef sub(a, b):\n    return a - b\n",
        ),
        (
            "test_calc.py",
            "from calc import add, sub\n\ndef test_add():\n    assert isinstance(add(1, 2), int)\n\ndef test_sub():\n    assert isinstance(sub(3, 1), int)\n",
        ),
    ]);
    let rep = p.run(&["--no-cache", "--jobs", "2"]);
    let score = rep["score"].as_f64().unwrap();
    assert!(
        score < 0.5,
        "weak tests should leave most mutants alive, got score={score}"
    );
}

/// Strong tests: mutations must be KILLED (score high).
#[test]
fn strong_tests_kill_mutants() {
    require_pytest();
    let p = Proj::new(&[
        (
            "calc.py",
            "def add(a, b):\n    return a + b\n\ndef sub(a, b):\n    return a - b\n",
        ),
        (
            "test_calc.py",
            "from calc import add, sub\n\ndef test_add():\n    assert add(2, 3) == 5\n\ndef test_sub():\n    assert sub(5, 3) == 2\n",
        ),
    ]);
    let rep = p.run(&["--no-cache", "--jobs", "2"]);
    let score = rep["score"].as_f64().unwrap();
    assert!(
        score >= 0.9,
        "strong tests should kill most mutants, got score={score}"
    );
}

/// Cache: a second run must hit the cache and produce identical verdicts.
#[test]
fn cache_rerun_is_stable() {
    require_pytest();
    let p = Proj::new(&[
        ("calc.py", "def add(a, b):\n    return a + b\n"),
        (
            "test_calc.py",
            "from calc import add\n\ndef test_add():\n    assert add(2, 3) == 5\n",
        ),
    ]);
    let rep1 = p.run(&["--jobs", "2"]);
    let rep2 = p.run(&["--jobs", "2"]);
    assert_eq!(
        rep1["score"], rep2["score"],
        "cache rerun changed the score"
    );
    assert_eq!(
        rep1["killed"], rep2["killed"],
        "cache rerun changed killed count"
    );
    assert_eq!(
        rep1["survived"], rep2["survived"],
        "cache rerun changed survived count"
    );
}

/// REGRESSION (.pyc write-through, campaign round batched-execution r1):
/// the mutating loader must never write bytecode. If it does, the next
/// import in the same worker runs the PREVIOUS mutant's code and verdicts
/// become order-dependent. Proof: run the same mutant twice in ONE worker
/// (jobs=1 forces sequential) interleaved with a different mutant; every
/// run must give the same verdict as a fresh isolated run.
#[test]
fn no_pyc_write_through_between_mutants() {
    require_pytest();
    let p = Proj::new(&[
        (
            "calc.py",
            "def add(a, b):\n    return a + b\n\ndef mul(a, b):\n    return a * b\n",
        ),
        (
            "test_calc.py",
            "from calc import add, mul\n\ndef test_add():\n    assert add(2, 3) == 5\n\ndef test_mul():\n    assert mul(2, 3) == 6\n",
        ),
    ]);
    // Full run: collect verdicts.
    let rep = p.run(&["--no-cache", "--jobs", "1"]);
    // No __pycache__ may exist anywhere in the project after a run.
    let mut pycache_dirs = 0;
    for entry in walkdir::WalkDir::new(p.path())
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_name() == "__pycache__" {
            pycache_dirs += 1;
        }
    }
    assert_eq!(
        pycache_dirs, 0,
        "muta wrote __pycache__ (mutated bytecode leaked)"
    );
    // Verdicts must be deterministic across two full runs.
    let rep2 = p.run(&["--no-cache", "--jobs", "1"]);
    assert_eq!(rep["killed"], rep2["killed"]);
    assert_eq!(rep["survived"], rep2["survived"]);
}

/// REGRESSION (one-shot finder, campaign direct-exec2 r1): with multiple
/// mutants served by one worker, a module-level finder would run mutant 2+
/// UNMUTATED. Proof: a project where the mutation is observable only on the
/// SECOND mutant in the same worker; if the finder is one-shot, mutant 2's
/// verdict equals the pristine code's (survives) instead of being killed.
#[test]
fn fresh_finder_per_mutant_in_worker() {
    require_pytest();
    // Two independent killable mutations in the same module. With a one-shot
    // finder, only the first import is mutated; the second mutant would run
    // pristine code and survive despite strong tests.
    let p = Proj::new(&[
        (
            "calc.py",
            "def add(a, b):\n    return a + b\n\ndef sub(a, b):\n    return a - b\n\ndef mul(a, b):\n    return a * b\n",
        ),
        (
            "test_calc.py",
            "from calc import add, sub, mul\n\ndef test_all():\n    assert add(2, 3) == 5\n    assert sub(5, 3) == 2\n    assert mul(2, 3) == 6\n",
        ),
    ]);
    let rep = p.run(&["--no-cache", "--jobs", "1"]);
    // Strong tests + three killable functions: score must be high. A one-shot
    // finder would leave later mutants surviving (score would drop).
    let score = rep["score"].as_f64().unwrap();
    assert!(
        score >= 0.8,
        "one-shot finder regression: later mutants ran unmutated, score={score}"
    );
}

/// Mutant verdicts from the run's ledger: (line, verdict, detail), by path.
fn ledger_verdicts(p: &Proj, path: &str) -> Vec<(u64, String, String)> {
    std::fs::read_to_string(p.path().join(".muta/run/events.ndjson"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["ev"] == "mutant" && e["path"] == path)
        .map(|e| {
            (
                e["line"].as_u64().unwrap(),
                e["verdict"].as_str().unwrap().to_string(),
                e["detail"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Three functions, in file order: f (healthy), g (the test misbehaves when g
/// is mutated), h (healthy, with a tight test). Everything after g in the
/// worker's queue must still get its real verdict.
fn misbehaving_g_project(on_mutated_g: &str) -> Proj {
    Proj::new(&[
        (
            "m.py",
            "def f(x):\n    return x + 1\n\ndef g(x):\n    return x * 2\n\ndef h(x):\n    return x + 2\n",
        ),
        (
            "test_m.py",
            &format!(
                "import os, time\nfrom m import f, g, h\n\ndef test_f():\n    assert f(1) == 2\n\ndef test_g():\n    if g(1) != 2:\n        {on_mutated_g}\n    assert g(1) == 2\n\ndef test_h():\n    assert h(1) == 3\n"
            ),
        ),
    ])
}

/// `--timeout` is enforced per mutant in worker mode: a mutant that hangs is
/// verdicted timeout after roughly that long, the worker is replaced, and the
/// mutants queued behind it still run (they used to be lost or marked
/// timeout wholesale once a worker's watchdog fired).
#[test]
fn hung_mutant_times_out_alone_and_worker_is_replaced() {
    require_pytest();
    let p = misbehaving_g_project("time.sleep(120)");
    let t = std::time::Instant::now();
    let rep = p.run(&[
        "--no-cache",
        "--no-direct",
        "--jobs",
        "1",
        "--timeout",
        "2",
        "--progress",
        "off",
    ]);
    assert!(
        t.elapsed().as_secs() < 60,
        "per-mutant timeout not enforced: run took {:?}",
        t.elapsed()
    );
    let g = ledger_verdicts(&p, "m.py")
        .into_iter()
        .filter(|(line, ..)| *line == 5)
        .collect::<Vec<_>>();
    assert!(!g.is_empty());
    for (_, verdict, detail) in &g {
        assert_eq!(verdict, "timeout", "g mutants hang: {detail}");
        assert!(detail.contains("--timeout 2s"), "detail: {detail}");
    }
    let h = ledger_verdicts(&p, "m.py")
        .into_iter()
        .filter(|(line, ..)| *line == 8)
        .collect::<Vec<_>>();
    assert!(!h.is_empty());
    assert!(
        h.iter().all(|(_, v, _)| v == "killed"),
        "mutants queued behind the hung ones must still run: {h:?}"
    );
    assert_eq!(rep["timeout"].as_u64().unwrap() as usize, g.len());
}

/// REGRESSION (relative --hook-dir, campaign batched-execution r1): a
/// relative --hook-dir must resolve; otherwise every mutant exits 4
/// ("No module named 'muta_plugin'"). The hook copy must live OUTSIDE the
/// scanned root, else its .py files become mutation targets and error.
#[test]
fn relative_hook_dir_works() {
    require_pytest();
    let p = Proj::new(&[
        ("calc.py", "def add(a, b):\n    return a + b\n"),
        (
            "test_calc.py",
            "from calc import add\n\ndef test_add():\n    assert add(2, 3) == 5\n",
        ),
    ]);
    // Hook copy as a sibling of the project root; reference it relatively.
    let dest = p.path().parent().unwrap().join("hook-copy");
    let _ = std::fs::remove_dir_all(&dest);
    copy_dir_recursive(&hook_dir(), &dest);
    let out = Command::new(muta_bin())
        .arg("run")
        .arg("--root")
        .arg(".")
        .arg("--tests")
        .arg(".")
        .arg("--python")
        .arg(python())
        .arg("--hook-dir")
        .arg("../hook-copy")
        .arg("--no-cache")
        .current_dir(p.path())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "relative --hook-dir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report_path = p.path().join(".muta").join("report.json");
    let rep: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(report_path).unwrap()).unwrap();
    assert!(rep["total"].as_u64().unwrap() > 0);
    assert_eq!(
        rep["error"].as_u64().unwrap(),
        0,
        "relative hook-dir caused errors"
    );
    std::fs::remove_dir_all(&dest).ok();
}

/// REGRESSION (condition-negation body bug, dev-workload r1): the
/// ConditionNegation operator must negate the CONDITION of an if/while, not
/// the body. Previously named_child(1) selected the consequence, producing
/// `not (return x)` -> syntax error -> every such mutant verdicted Error (and
/// errors inflate the score). Proof: a project whose only killable mutations
/// are condition negations must produce zero errors and a high kill rate.
#[test]
fn condition_negation_negates_condition_not_body() {
    require_pytest();
    let p = Proj::new(&[
        (
            "calc.py",
            "def classify(n):\n    if n < 0:\n        return -1\n    if n > 0:\n        return 1\n    return 0\n",
        ),
        (
            "test_calc.py",
            "from calc import classify\n\ndef test_negative():\n    assert classify(-5) == -1\n\ndef test_positive():\n    assert classify(5) == 1\n\ndef test_zero():\n    assert classify(0) == 0\n",
        ),
    ]);
    let rep = p.run(&[
        "--no-cache",
        "--jobs",
        "1",
        "--operators",
        "condition-negation",
    ]);
    assert_eq!(
        rep["error"].as_u64().unwrap(),
        0,
        "condition negation produced unparseable mutants"
    );
    let total = rep["total"].as_u64().unwrap();
    assert!(total >= 2, "expected condition mutants, got {total}");
    assert_eq!(
        rep["killed"].as_u64().unwrap(),
        total,
        "negated conditions must be killed by the tests"
    );
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in walkdir::WalkDir::new(src)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let rel = entry.path().strip_prefix(src).unwrap();
        let target = dst.join(rel);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(target).unwrap();
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn muta_json(args: &[&str]) -> serde_json::Value {
    let out = Command::new(muta_bin()).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "muta {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// An agent that was not attached to the run must be able to reconstruct what
/// happened from `.muta/run/`: the final status agrees with the report, and
/// the ledger holds exactly one verdict line per mutant.
#[test]
fn run_leaves_status_and_event_ledger_that_match_the_report() {
    require_pytest();
    let p = Proj::new(&[
        (
            "calc.py",
            "def add(a, b):\n    return a + b\n\ndef sub(a, b):\n    return a - b\n",
        ),
        (
            "test_calc.py",
            "from calc import add, sub\n\ndef test_add():\n    assert add(1, 2) == 3\n\ndef test_sub():\n    assert isinstance(sub(3, 1), int)\n",
        ),
    ]);
    let rep = p.run(&["--no-cache", "--jobs", "2", "--progress", "off"]);
    let total = rep["total"].as_u64().unwrap();
    assert!(rep["survived"].as_u64().unwrap() >= 1, "need a survivor");

    let run_dir = p.path().join(".muta").join("run");
    let status = read_json(&run_dir.join("status.json"));
    assert_eq!(status["state"], "finished");
    assert_eq!(status["done"].as_u64().unwrap(), total);
    assert_eq!(status["total"].as_u64().unwrap(), total);
    for k in ["killed", "survived", "timeout", "error"] {
        assert_eq!(status["counts"][k], rep[k], "status count {k} != report");
    }

    let ledger = std::fs::read_to_string(run_dir.join("events.ndjson")).unwrap();
    let mutants: Vec<serde_json::Value> = ledger
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["ev"] == "mutant")
        .collect();
    assert_eq!(mutants.len() as u64, total, "one ledger line per mutant");
    let survived_in_ledger = mutants
        .iter()
        .filter(|e| e["verdict"] == "survived")
        .count();
    assert_eq!(survived_in_ledger as u64, rep["survived"].as_u64().unwrap());

    // `muta status` reads the same state from a separate process.
    let via_cli = muta_json(&[
        "status",
        "--json-only",
        "--root",
        p.path().to_str().unwrap(),
    ]);
    assert_eq!(via_cli["state"], "finished");
}

/// A run killed mid-flight leaves state "running" on disk. `muta status` must
/// say it crashed rather than report progress that will never advance.
#[cfg(unix)]
#[test]
fn status_reports_crashed_when_run_process_is_gone() {
    let dir = tempfile::TempDir::new().unwrap();
    let run_dir = dir.path().join(".muta").join("run");
    std::fs::create_dir_all(&run_dir).unwrap();
    let mut dead = Command::new("true").spawn().unwrap();
    dead.wait().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        run_dir.join("status.json"),
        serde_json::json!({
            "state": "running", "phase": "run", "pid": dead.id(),
            "updated_at": now, "total": 10, "done": 4, "workers": [], "warnings": [],
        })
        .to_string(),
    )
    .unwrap();
    let v = muta_json(&[
        "status",
        "--json-only",
        "--root",
        dir.path().to_str().unwrap(),
    ]);
    assert_eq!(v["state"], "crashed");
    assert!(
        v["warnings"].to_string().contains("is gone"),
        "warnings: {}",
        v["warnings"]
    );
}

/// When a worker process dies on a mutant, only that mutant is blamed, with
/// its exit status; the worker is replaced and the mutants queued behind it
/// get real verdicts (they used to be written off as "not run").
#[test]
fn worker_death_blames_only_the_culprit_and_the_queue_continues() {
    require_pytest();
    let p = misbehaving_g_project("os._exit(3)");
    p.run(&[
        "--no-cache",
        "--no-direct",
        "--jobs",
        "1",
        "--progress",
        "off",
    ]);
    let all = ledger_verdicts(&p, "m.py");
    let g: Vec<_> = all.iter().filter(|(l, ..)| *l == 5).collect();
    assert!(!g.is_empty());
    for (_, verdict, detail) in &g {
        assert_eq!(verdict, "error");
        assert!(
            detail.contains("died while running this mutant") && detail.contains('3'),
            "detail should name death and exit status 3, got {detail:?}"
        );
    }
    assert!(
        all.iter().all(|(_, _, d)| !d.contains("not run")),
        "no mutant may be written off unrun: {all:?}"
    );
    let h: Vec<_> = all.iter().filter(|(l, ..)| *l == 8).collect();
    assert!(!h.is_empty());
    assert!(
        h.iter().all(|(_, v, _)| v == "killed"),
        "mutants behind the culprits must run on a fresh worker: {h:?}"
    );
}

/// `timeout` in muta.toml is documented config; it was parsed and then
/// ignored (only the CLI flag reached the runner).
#[test]
fn timeout_from_config_file_is_enforced() {
    require_pytest();
    let p = misbehaving_g_project("time.sleep(120)");
    std::fs::write(p.path().join("muta.toml"), "timeout = 2\n").unwrap();
    let t = std::time::Instant::now();
    p.run(&[
        "--no-cache",
        "--no-direct",
        "--jobs",
        "1",
        "--progress",
        "off",
    ]);
    assert!(
        t.elapsed().as_secs() < 60,
        "timeout from muta.toml ignored: run took {:?}",
        t.elapsed()
    );
    let g: Vec<_> = ledger_verdicts(&p, "m.py")
        .into_iter()
        .filter(|(l, ..)| *l == 5)
        .collect();
    assert!(
        !g.is_empty()
            && g.iter()
                .all(|(_, v, d)| v == "timeout" && d.contains("--timeout 2s")),
        "g mutants must time out at the configured 2s: {g:?}"
    );
}

/// The pytest plugin is embedded in the binary: no --hook-dir, no plugin file
/// next to the executable, and the run still works.
#[test]
fn runs_without_hook_dir() {
    require_pytest();
    let p = Proj::new(&[
        ("calc.py", "def add(a, b):\n    return a + b\n"),
        (
            "test_calc.py",
            "from calc import add\n\ndef test_add():\n    assert add(2, 3) == 5\n",
        ),
    ]);
    // cwd = project dir, so a `hook/` lookup relative to cwd cannot rescue it.
    let out = Command::new(muta_bin())
        .current_dir(p.path())
        .arg("run")
        .arg("--root")
        .arg(p.path())
        .arg("--tests")
        .arg(".")
        .arg("--python")
        .arg(python())
        .arg("--no-cache")
        .arg("--progress")
        .arg("off")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run without --hook-dir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep = read_json(&p.path().join(".muta").join("report.json"));
    assert!(rep["killed"].as_u64().unwrap() >= 1, "report: {rep}");
    assert_eq!(rep["error"].as_u64().unwrap(), 0, "report: {rep}");
}

/// Bytecode left by any earlier pytest run is valid for the unmutated source.
/// If the import machinery prefers it, the mutation is silently never applied
/// and every mutant "survives" (0% on a suite that kills them all).
#[test]
fn stale_bytecode_does_not_hide_mutations() {
    require_pytest();
    for extra in [
        vec!["--no-cache", "--jobs", "1"],
        vec!["--no-cache", "--jobs", "1", "--no-direct"],
        vec!["--no-cache", "--no-worker"],
    ] {
        let p = Proj::new(&[
            (
                "calc.py",
                "def add(a, b):\n    return a + b\n\ndef sub(a, b):\n    return a - b\n",
            ),
            (
                "test_calc.py",
                "from calc import add, sub\n\ndef test_add():\n    assert add(2, 3) == 5\n\ndef test_sub():\n    assert sub(5, 3) == 2\n",
            ),
        ]);
        let st = Command::new(python())
            .args(["-m", "py_compile", "calc.py"])
            .current_dir(p.path())
            .status()
            .unwrap();
        assert!(st.success());
        assert!(
            p.path().join("__pycache__").is_dir(),
            "precondition: valid bytecode for calc.py exists"
        );
        let rep = p.run(&extra);
        let score = rep["score"].as_f64().unwrap();
        assert!(
            score >= 0.9,
            "stale bytecode hid the mutations with {extra:?}: score={score}"
        );
    }
}

/// A survivor in a module no test ever imports was never exercised. The
/// verdict stays `survived` (the tests do pass), but the ledger must say the
/// mutated module was never loaded so nobody reads it as evidence.
#[test]
fn survivor_in_never_imported_module_is_marked_unexercised() {
    require_pytest();
    let p = Proj::new(&[
        ("calc.py", "def add(a, b):\n    return a + b\n"),
        ("unused.py", "def twice(x):\n    return x * 2\n"),
        (
            "test_calc.py",
            "from calc import add\n\ndef test_add():\n    assert add(2, 3) == 5\n",
        ),
    ]);
    let rep = p.run(&[
        "--no-cache",
        "--jobs",
        "1",
        "--no-direct",
        "--progress",
        "off",
    ]);
    assert!(
        rep["survivors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["path"] == "unused.py"),
        "unused.py mutants must survive"
    );
    let ledger = std::fs::read_to_string(p.path().join(".muta/run/events.ndjson")).unwrap();
    let unexercised = ledger
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["ev"] == "mutant" && e["path"] == "unused.py")
        .all(|e| e["detail"].as_str().unwrap().contains("never imported"));
    assert!(
        unexercised,
        "unused.py survivors must be marked never imported"
    );
    let calc_marked = ledger
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["ev"] == "mutant" && e["path"] == "calc.py")
        .any(|e| e["detail"].as_str().unwrap().contains("never imported"));
    assert!(!calc_marked, "exercised module must not be marked");
}

/// (path, line, col, operator) -> verdicts, plus every detail, from a run's
/// ledger.
fn verdicts_of(p: &Proj, extra: &[&str]) -> (Vec<String>, String) {
    let mut args = vec![
        "--no-cache",
        "--no-direct",
        "--jobs",
        "1",
        "--progress",
        "off",
    ];
    args.extend(extra);
    p.run(&args);
    let ledger = std::fs::read_to_string(p.path().join(".muta/run/events.ndjson")).unwrap();
    let mutants: Vec<serde_json::Value> = ledger
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["ev"] == "mutant")
        .collect();
    let mut verdicts: Vec<String> = mutants
        .iter()
        .map(|e| {
            format!(
                "{}:{}:{} {} {}",
                e["path"], e["line"], e["col"], e["operator"], e["verdict"]
            )
        })
        .collect();
    verdicts.sort();
    let details = mutants
        .iter()
        .map(|e| e["detail"].as_str().unwrap().to_string() + "\n")
        .collect();
    (verdicts, details)
}

/// Running only the tests that execute a mutated function must give the same
/// verdicts as the full suite, also when tests reach the function's result
/// without calling it: through a cache, a module fixture, or state left
/// behind in the module.
#[test]
fn selected_tests_give_the_full_suites_verdicts() {
    require_pytest();
    let p = Proj::new(&[
        (
            "plain.py",
            "def f(x):\n    return x + 3\n\ndef g(x):\n    return x * 5\n\ndef unused(x):\n    return x - 7\n",
        ),
        (
            "cached.py",
            "import functools\n\n@functools.lru_cache\ndef table():\n    return 2 + 3\n",
        ),
        ("fixed.py", "def build():\n    return [2 + 5]\n"),
        (
            "state.py",
            "Q = []\n\ndef push(x):\n    Q.append(x)\n    Q.pop(-2 + 1)\n    return x\n\ndef size():\n    return len(Q)\n",
        ),
        (
            "test_plain.py",
            "from plain import f, g\n\ndef test_f():\n    assert f(1) == 4\n\ndef test_g():\n    assert g(2) == 10\n\ndef test_weak():\n    assert g(1)\n",
        ),
        (
            "test_cached.py",
            "from cached import table\n\ndef test_first():\n    assert table()\n\ndef test_second():\n    assert table() == 5\n",
        ),
        (
            "test_fixed.py",
            "import pytest\nfrom fixed import build\n\n@pytest.fixture(scope='module')\ndef built():\n    return build()\n\ndef test_first(built):\n    assert built\n\ndef test_second(built):\n    assert built == [7]\n",
        ),
        (
            "test_state.py",
            "import state\n\ndef test_push():\n    try:\n        state.push(1)\n    except Exception:\n        pass\n\ndef test_residue():\n    assert state.Q == []\n",
        ),
    ]);
    let (full, _) = verdicts_of(&p, &["--no-select"]);
    let (selected, details) = verdicts_of(&p, &[]);
    assert_eq!(selected, full);
    assert!(
        details.contains("no test executes the mutated function"),
        "selection was not active: {details}"
    );
    assert!(
        full.iter()
            .any(|v| v.contains("cached.py") && v.contains("killed"))
            && full
                .iter()
                .any(|v| v.contains("fixed.py") && v.contains("killed"))
            && full
                .iter()
                .any(|v| v.contains("state.py") && v.contains("killed")),
        "the tricky modules must have mutants only the second test kills: {full:?}"
    );
}

/// A test that needs an earlier one would fail when run without it, and the
/// mutant would be reported killed for the wrong reason.
#[test]
fn order_dependent_suite_is_never_run_selectively() {
    require_pytest();
    let p = Proj::new(&[
        (
            "m.py",
            "def f(x):\n    return x + 3\n\ndef g(x):\n    return x * 5\n\ndef h(x):\n    return x - 7\n",
        ),
        (
            "test_m.py",
            "import m\nseen = []\n\ndef test_setup():\n    seen.append(m.h(9))\n\ndef test_f():\n    assert seen\n    assert m.f(1)\n\ndef test_g():\n    assert m.g(1)\n",
        ),
    ]);
    let (full, _) = verdicts_of(&p, &["--no-select"]);
    let (selected, details) = verdicts_of(&p, &[]);
    assert_eq!(selected, full);
    assert!(
        full.iter()
            .any(|v| v.contains("m.py\":2") && v.contains("survived")),
        "f's mutants survive the full suite: {full:?}"
    );
    assert!(!details.contains("1 passed"), "ran a subset: {details}");
}

/// Packages installed inside the project (an in-tree virtualenv) are not
/// project code: they must stay imported between mutants. Purging them
/// re-imported pytest itself for every mutant.
#[test]
fn installed_packages_inside_the_project_are_imported_once() {
    require_pytest();
    let p = Proj::new(&[
        ("calc.py", "def add(a, b):\n    return a + b + 5\n"),
        (
            "conftest.py",
            "import os, site, sys\nd = site.getusersitepackages()\nos.makedirs(d, exist_ok=True)\nwith open(os.path.join(d, 'installed.py'), 'w') as f:\n    f.write(\"open('imports.log', 'a').write('x')\\n\")\nif d not in sys.path:\n    sys.path.append(d)\nimport installed\n",
        ),
        (
            "test_calc.py",
            "from calc import add\n\ndef test_add():\n    assert add(1, 2) == 8\n",
        ),
    ]);
    let out = Command::new(muta_bin())
        .args([
            "run",
            "--no-cache",
            "--no-direct",
            "--jobs",
            "1",
            "--tests",
            ".",
        ])
        .arg("--root")
        .arg(p.path())
        .arg("--python")
        .arg(python())
        .env("PYTHONUSERBASE", p.path().join(".venv"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let report = read_json(&p.path().join(".muta/report.json"));
    assert!(report["killed"].as_u64().unwrap() > 1, "{report}");
    let imports = std::fs::read_to_string(p.path().join("imports.log")).unwrap();
    assert_eq!(imports, "x", "one import in the only worker");
}

/// `1` used to be "mutated" to `1`: a survivor no test could ever kill.
#[test]
fn no_mutant_equals_the_original_source() {
    let p = Proj::new(&[("m.py", "def f(x):\n    return x + 1 - 0 + 2\n")]);
    let out = Command::new(muta_bin())
        .args(["mutants", "--operators", "number-literal", "--root"])
        .arg(p.path())
        .output()
        .unwrap();
    let listed = String::from_utf8_lossy(&out.stdout);
    assert_eq!(listed.lines().count(), 1, "only the 2 changes: {listed}");
}
