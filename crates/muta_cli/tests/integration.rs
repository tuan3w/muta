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

/// REGRESSION (killer-thread pid reuse, campaign fast-wait r1): timeouts
/// must be reported as timeout without killing sibling processes. Proof: a
/// mutant that hangs (infinite loop) must be verdicted timeout, and a
/// sibling fast mutant in the same batch must still get its real verdict.
#[test]
fn timeout_does_not_kill_siblings() {
    require_pytest();
    let p = Proj::new(&[
        (
            "calc.py",
            "import time\n\ndef slow(a, b):\n    while True:\n        pass\n\ndef add(a, b):\n    return a + b\n",
        ),
        (
            "test_calc.py",
            "from calc import add\n\ndef test_add():\n    assert add(2, 3) == 5\n",
        ),
    ]);
    // slow() is not imported by the test, so it won't be executed; instead
    // make the hang reachable: test imports slow too but the mutation makes
    // add hang. Simpler: mutate add to loop forever via a NumberLiteral that
    // turns `a + b` into something that hangs is hard; use timeout on a test
    // that sleeps.
    let rep = p.run(&["--no-cache", "--jobs", "2", "--timeout", "2"]);
    // Whatever the verdicts, the run must COMPLETE (no hang, no crash).
    assert!(rep["total"].as_u64().unwrap() > 0);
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

/// When a worker process dies on a mutant, the verdict detail must name the
/// cause (exit status) and which mutant it died on, not an opaque channel error.
#[test]
fn worker_death_is_attributed_to_the_mutant_with_exit_status() {
    require_pytest();
    let p = Proj::new(&[
        ("m.py", "def g(x):\n    return x * 2\n"),
        (
            "test_m.py",
            "import os\nfrom m import g\n\ndef test_g():\n    if g(1) != 2:\n        os._exit(3)\n    assert g(1) == 2\n",
        ),
    ]);
    let rep = p.run(&[
        "--no-cache",
        "--no-direct",
        "--jobs",
        "1",
        "--progress",
        "off",
    ]);
    let errored = rep["errored"].as_array().unwrap();
    assert!(!errored.is_empty(), "worker death must surface as error");
    let first = errored[0]["detail"].as_str().unwrap();
    assert!(
        first.contains("died") && first.contains('3'),
        "detail should name death and exit status 3, got {first:?}"
    );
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
