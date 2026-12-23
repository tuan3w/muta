//! muta: the fastest Python mutation tester.
//!
//! Usage:
//!   muta run                     # mutate + test, incremental
//!   muta mutants                 # list generated mutants (no test run)
//!   muta report                  # show last report

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use walkdir::WalkDir;

use muta_engine::cache::{Cache, edit_key};
use muta_engine::mutate::{Mutant, Operator};
use muta_engine::runner::{MutantOutcome, RunConfig, Runner, TestVerdict};
use muta_engine::source::SourceFile;

mod progress;
use progress::{ProgressMode, RunObserver};

#[derive(Parser)]
#[command(
    name = "muta",
    version,
    about = "AST-driven Python mutation testing, built for speed"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,

    /// Project root (default: cwd).
    #[arg(long, global = true, default_value = ".")]
    root: PathBuf,

    /// Python interpreter to run tests with (default: python3).
    #[arg(long, global = true)]
    python: Option<String>,

    /// Test directory or file(s) passed to pytest.
    #[arg(long, global = true, num_args = 1..)]
    tests: Vec<String>,

    /// Per-mutant timeout in seconds (default: 10x the unmutated suite + 5s,
    /// at most 30).
    #[arg(long, global = true)]
    timeout: Option<u64>,

    /// Parallel worker jobs.
    #[arg(long, global = true)]
    jobs: Option<usize>,

    /// Only mutate these operators (comma list: arithmetic,comparison,boolean,
    /// number-literal,call-return,decorator,condition-negation,return-value,
    /// off-by-one,augmented).
    #[arg(long, global = true, value_delimiter = ',')]
    operators: Vec<String>,

    /// Exclude paths (globs not supported in v1; exact file or dir prefix).
    #[arg(long, global = true, value_delimiter = ',')]
    exclude: Vec<String>,

    /// Disable the verdict cache (force full re-run).
    #[arg(long, global = true)]
    no_cache: bool,

    /// Include test files in mutation (default: exclude them).
    #[arg(long, global = true)]
    no_exclude_tests: bool,
    /// One fresh pytest subprocess per mutant (legacy mode; worker mode is
    /// the default and much faster).
    #[arg(long, global = true)]
    no_worker: bool,
    /// Disable the sound direct-exec fast path (pytest worker for everything).
    #[arg(long, global = true)]
    no_direct: bool,
    /// Run the whole test suite for every pytest-path mutant instead of only
    /// the tests that execute the mutated function.
    #[arg(long, global = true)]
    no_select: bool,

    /// Use this directory's muta_plugin.py instead of the one embedded in the
    /// binary (for developing the plugin).
    #[arg(long, global = true)]
    hook_dir: Option<PathBuf>,

    /// Write the JSON report to this file in addition to the human-readable one.
    #[arg(long, global = true)]
    json: Option<PathBuf>,

    /// Print the raw JSON report instead of the human-readable table.
    #[arg(long, global = true)]
    json_only: bool,

    /// Live progress on stderr during `run`: auto (redrawn line on a
    /// terminal, a plain line every few seconds otherwise), json (one status
    /// object per second), off. State is always written to .muta/run/.
    #[arg(long, global = true, value_enum, default_value = "auto")]
    progress: ProgressMode,
}

#[derive(Subcommand)]
enum Cmd {
    /// Generate mutants and run the test suite against each.
    Run,
    /// Generate mutants only (no test execution).
    Mutants,
    /// Print the last saved report.
    Report,
    /// Show the mutated source for one mutant (file:line[:col]).
    Show {
        /// Mutant location, e.g. calc.py:12 or calc.py:12:8.
        mutant: String,
    },
    /// Show what a run is doing (or did): phase, counts, rate/eta, per-worker
    /// state, stall warnings. Works from another process while `run` is in
    /// flight and after it crashed. Use --json-only for machine output.
    Status,
    /// Print the run's event ledger (.muta/run/events.ndjson) as NDJSON.
    Events {
        /// Only the last N matching lines.
        #[arg(long, default_value_t = 50)]
        tail: usize,
        /// Only mutant events with this verdict (killed|survived|timeout|error).
        #[arg(long)]
        verdict: Option<String>,
        /// Only events of this kind (mutant|phase|plan|worker_start|worker_end|run_start|run_end).
        #[arg(long)]
        ev: Option<String>,
    },
}

fn parse_operators(names: &[String]) -> Result<Vec<Operator>> {
    if names.is_empty() {
        return Ok(Operator::ALL.to_vec());
    }
    let mut out = Vec::new();
    for n in names {
        let op = match n.to_lowercase().as_str() {
            "arithmetic" => Operator::Arithmetic,
            "comparison" => Operator::Comparison,
            "boolean" => Operator::Boolean,
            "number-literal" | "numberliteral" => Operator::NumberLiteral,
            "call-return" | "callreturn" => Operator::CallReturn,
            "decorator" => Operator::Decorator,
            "condition-negation" | "conditionnegation" => Operator::ConditionNegation,
            "return-value" | "returnvalue" => Operator::ReturnValue,
            "off-by-one" | "offbyone" => Operator::OffByOne,
            "augmented" => Operator::Augmented,
            other => bail!("unknown operator: {other}"),
        };
        if !out.contains(&op) {
            out.push(op);
        }
    }
    Ok(out)
}

fn collect_python_files(
    root: &Path,
    exclude: &[String],
    exclude_tests: bool,
) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root).into_iter().filter_entry(|e| {
        let name = e.file_name().to_string_lossy();
        !matches!(
            name.as_ref(),
            ".git"
                | ".venv"
                | "venv"
                | "target"
                | "__pycache__"
                | ".muta"
                | "mutants"
                | "node_modules"
        )
    }) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.path().extension().map(|x| x != "py").unwrap_or(true) {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .to_string();
        if exclude.iter().any(|x| rel.starts_with(x.as_str())) {
            continue;
        }
        if exclude_tests {
            let name = entry.file_name().to_string_lossy();
            let is_test = name.starts_with("test_")
                || name.ends_with("_test.py")
                || rel.starts_with("tests/")
                || rel.starts_with("test/");
            if is_test {
                continue;
            }
        }
        out.push(entry.path().to_path_buf());
    }
    Ok(out)
}

/// Project configuration, resolved from (lowest to highest precedence):
/// built-in defaults < muta.toml < setup.cfg [mutmut]/[muta] <
/// pyproject.toml [tool.muta] < CLI flags.
///
/// setup.cfg compatibility: mutmut's `[mutmut]` section keys are read with
/// mutmut's names (paths_to_mutate, tests_dir, runner, python) so an existing
/// mutmut config works with muta unchanged; `[muta]` keys take precedence
/// over `[mutmut]` when both exist.
#[derive(Default, Clone)]
struct Config {
    paths_to_mutate: Vec<String>,
    tests: Vec<String>,
    python: Option<String>,
    timeout: Option<u64>,
    jobs: Option<usize>,
    operators: Vec<String>,
    exclude: Vec<String>,
    no_exclude_tests: Option<bool>,
}

/// Minimal RFC 822-style parser for setup.cfg (the format mutmut uses).
fn parse_setup_cfg(text: &str) -> std::collections::BTreeMap<String, Vec<(String, String)>> {
    let mut sections: std::collections::BTreeMap<String, Vec<(String, String)>> =
        std::collections::BTreeMap::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current = Some(line[1..line.len() - 1].trim().to_string());
            sections.entry(current.clone().unwrap()).or_default();
            continue;
        }
        if let Some(sec) = &current
            && let Some((k, v)) = line.split_once('=')
        {
            sections
                .get_mut(sec)
                .unwrap()
                .push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    sections
}

/// Split a mutmut-style value list: newlines and commas are separators
/// (mutmut uses newline-separated lists in setup.cfg).
fn split_list(v: &str) -> Vec<String> {
    v.split([',', '\n'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn load_config(root: &Path) -> Config {
    let mut cfg = Config::default();

    // 1. muta.toml (Rust-native, toml table at top level)
    if let Ok(text) = std::fs::read_to_string(root.join("muta.toml"))
        && let Ok(v) = text.parse::<toml::Value>()
    {
        let t = &v;
        if let Some(x) = t.get("paths_to_mutate").and_then(|x| x.as_array()) {
            cfg.paths_to_mutate = x
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect();
        }
        if let Some(x) = t.get("tests").and_then(|x| x.as_array()) {
            cfg.tests = x
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect();
        }
        if let Some(x) = t.get("python").and_then(|x| x.as_str()) {
            cfg.python = Some(String::from(x));
        }
        if let Some(x) = t.get("timeout").and_then(|x| x.as_integer()) {
            cfg.timeout = Some(x as u64);
        }
        if let Some(x) = t.get("jobs").and_then(|x| x.as_integer()) {
            cfg.jobs = Some(x as usize);
        }
        if let Some(x) = t.get("operators").and_then(|x| x.as_array()) {
            cfg.operators = x
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect();
        }
        if let Some(x) = t.get("exclude").and_then(|x| x.as_array()) {
            cfg.exclude = x
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect();
        }
        if let Some(x) = t.get("no_exclude_tests").and_then(|x| x.as_bool()) {
            cfg.no_exclude_tests = Some(x);
        }
    }

    // 2. setup.cfg: [mutmut] first (compat), then [muta] overrides.
    if let Ok(text) = std::fs::read_to_string(root.join("setup.cfg")) {
        let sections = parse_setup_cfg(&text);
        for sec in ["mutmut", "muta"] {
            if let Some(pairs) = sections.get(sec) {
                for (k, v) in pairs {
                    match k.as_str() {
                        "paths_to_mutate" | "paths" => cfg.paths_to_mutate = split_list(v),
                        "tests_dir" | "tests" => cfg.tests = split_list(v),
                        "python" => cfg.python = Some(v.clone()),
                        "timeout" => cfg.timeout = v.parse().ok(),
                        "jobs" | "concurrency" => cfg.jobs = v.parse().ok(),
                        "operators" => cfg.operators = split_list(v),
                        "exclude" => cfg.exclude = split_list(v),
                        "no_exclude_tests" => {
                            cfg.no_exclude_tests = Some(v == "1" || v.eq_ignore_ascii_case("true"))
                        }
                        // mutmut's `runner` (e.g. "python -m pytest -x -q") is
                        // honoured for its tests_dir semantics only; muta always
                        // drives pytest itself, so the runner binary is ignored.
                        _ => {}
                    }
                }
            }
        }
    }

    // 3. pyproject.toml [tool.muta].
    if let Ok(text) = std::fs::read_to_string(root.join("pyproject.toml"))
        && let Ok(v) = text.parse::<toml::Value>()
        && let Some(t) = v.get("tool").and_then(|t| t.get("muta"))
    {
        if let Some(x) = t.get("paths_to_mutate").and_then(|x| x.as_array()) {
            cfg.paths_to_mutate = x
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect();
        }
        if let Some(x) = t.get("tests").and_then(|x| x.as_array()) {
            cfg.tests = x
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect();
        }
        if let Some(x) = t.get("python").and_then(|x| x.as_str()) {
            cfg.python = Some(String::from(x));
        }
        if let Some(x) = t.get("timeout").and_then(|x| x.as_integer()) {
            cfg.timeout = Some(x as u64);
        }
        if let Some(x) = t.get("jobs").and_then(|x| x.as_integer()) {
            cfg.jobs = Some(x as usize);
        }
        if let Some(x) = t.get("operators").and_then(|x| x.as_array()) {
            cfg.operators = x
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect();
        }
        if let Some(x) = t.get("exclude").and_then(|x| x.as_array()) {
            cfg.exclude = x
                .iter()
                .filter_map(|x| x.as_str())
                .map(String::from)
                .collect();
        }
        if let Some(x) = t.get("no_exclude_tests").and_then(|x| x.as_bool()) {
            cfg.no_exclude_tests = Some(x);
        }
    }

    cfg
}

/// Resolve the effective test args: CLI flags > config > default.
fn resolve_tests(cli_tests: &[String], cfg: &Config) -> Vec<String> {
    if !cli_tests.is_empty() {
        return cli_tests.to_vec();
    }
    if !cfg.tests.is_empty() {
        return cfg.tests.clone();
    }
    vec!["tests".to_string(), "-q".to_string()]
}

/// Resolve source files: explicit --exclude/paths from CLI+config, or scan.
/// `paths_to_mutate` (mutmut compat): when set, ONLY those paths are mutated
/// (mutmut semantics), overriding the whole-tree scan.
fn resolve_sources(
    root: &Path,
    cli_exclude: &[String],
    cli_no_exclude_tests: bool,
    cfg: &Config,
) -> Result<Vec<PathBuf>> {
    let mut exclude: Vec<String> = cfg.exclude.clone();
    exclude.extend(cli_exclude.iter().cloned());
    // collect_python_files' third param is `exclude_tests` (true = skip test
    // files); the CLI/config flag is `no_exclude_tests` (true = include them).
    // Invert here.
    let exclude_tests = !(cfg.no_exclude_tests.unwrap_or(false) || cli_no_exclude_tests);
    if !cfg.paths_to_mutate.is_empty() {
        // mutmut paths_to_mutate: explicit file/dir list, nothing else scanned.
        let mut out = Vec::new();
        for p in &cfg.paths_to_mutate {
            let path = root.join(p);
            if path.is_dir() {
                let walker = WalkDir::new(&path)
                    .into_iter()
                    .filter_entry(|e| e.file_name() != ".muta");
                for entry in walker.filter_map(|e| e.ok()) {
                    if entry.file_type().is_file()
                        && entry.path().extension().map(|x| x == "py").unwrap_or(false)
                    {
                        out.push(entry.path().to_path_buf());
                    }
                }
            } else if path.is_file() {
                out.push(path);
            }
        }
        return Ok(out);
    }
    collect_python_files(root, &exclude, exclude_tests)
}

fn main() -> Result<()> {
    let mut cli = Cli::parse();
    let root = cli.root.canonicalize()?;
    // Read-only inspection commands need neither config nor a source scan.
    match &cli.cmd {
        Cmd::Status => return progress::status(&root, cli.json_only),
        Cmd::Events { tail, verdict, ev } => {
            return progress::events(&root, *tail, verdict.as_deref(), ev.as_deref());
        }
        _ => {}
    }
    let cfg = load_config(&root);
    // The documented `timeout` config key was parsed but never used.
    cli.timeout = cli.timeout.or(cfg.timeout);
    let operators = if cli.operators.is_empty() {
        parse_operators(&cfg.operators)?
    } else {
        parse_operators(&cli.operators)?
    };
    let test_args = resolve_tests(&cli.tests, &cfg);
    let jobs = cli.jobs.or(cfg.jobs).unwrap_or_else(num_cpus::get);

    let files = resolve_sources(&root, &cli.exclude, cli.no_exclude_tests, &cfg)?;
    let mut sources: HashMap<Arc<str>, SourceFile> = HashMap::new();
    for p in &files {
        let rel = p.strip_prefix(&root)?.to_string_lossy().to_string();
        let bytes = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
        sources.insert(Arc::from(rel.as_str()), SourceFile::new(rel, bytes));
    }

    match cli.cmd {
        Cmd::Mutants => {
            let mut total = 0usize;
            let mut all: Vec<Mutant> = Vec::new();
            for sf in sources.values() {
                let ms = muta_engine::mutate::collect_mutants(sf, &operators)?;
                total += ms.len();
                all.extend(ms);
            }
            all.sort_by_key(|m| (m.path.to_string(), m.line, m.col));
            for m in &all {
                let rep = String::from_utf8_lossy(&m.replacement);
                println!(
                    "{}:{}:{} {:?} {:?}..{:?} -> {:?}",
                    m.path, m.line, m.col, m.operator, m.start, m.end, rep
                );
            }
            eprintln!("{} mutants across {} files", total, sources.len());
            Ok(())
        }
        Cmd::Report => {
            let path = root.join(".muta").join("report.json");
            let bytes = std::fs::read(&path).context("no report found; run `muta run` first")?;
            let report: serde_json::Value = serde_json::from_slice(&bytes)?;
            if cli.json_only {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_report_table(&report);
            }
            Ok(())
        }
        Cmd::Show { mutant } => show(&mutant, &operators, &sources),
        Cmd::Run => run(&cli, &root, &operators, test_args, jobs, &sources),
        Cmd::Status | Cmd::Events { .. } => unreachable!("handled before the source scan"),
    }
}

/// `muta show <file:line[:col]>`: print the original and mutated source for
/// one mutant, highlighting the edited range.
fn show(spec: &str, operators: &[Operator], sources: &HashMap<Arc<str>, SourceFile>) -> Result<()> {
    // Parse "path:line" or "path:line:col".
    let (path, line, col) = parse_mutant_spec(spec)?;
    let sf = sources
        .get(path.as_str())
        .with_context(|| format!("no source file {path:?} in scan set"))?;
    let mutants = muta_engine::mutate::collect_mutants(sf, operators)?;
    let matches: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.line == line && col.map(|c| m.col == c).unwrap_or(true))
        .collect();
    if matches.is_empty() {
        let loc = format!(
            "{path}:{line}{}",
            col.map(|c| format!(":{c}")).unwrap_or_default()
        );
        bail!("no mutant at {loc}")
    }
    let orig = String::from_utf8_lossy(&sf.bytes);
    for (i, m) in matches.iter().enumerate() {
        if matches.len() > 1 {
            println!(
                "--- mutant {}/{}: {}:{}:{} {:?} -> {:?} ---",
                i + 1,
                matches.len(),
                m.path,
                m.line,
                m.col,
                m.operator,
                String::from_utf8_lossy(&m.replacement)
            );
        }
        let mutated = sf.apply(m.start, m.end, &m.replacement);
        let mutated_src = String::from_utf8_lossy(&mutated);
        if matches.len() == 1 {
            println!(
                "{}:{}:{}  {:?}  bytes {}..{}",
                m.path, m.line, m.col, m.operator, m.start, m.end
            );
            println!();
        }
        print_diff(&orig, &mutated_src);
        if i + 1 < matches.len() {
            println!();
        }
    }
    Ok(())
}

fn parse_mutant_spec(spec: &str) -> Result<(String, u32, Option<u32>)> {
    let mut parts = spec.split(':');
    let path = parts
        .next()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("invalid mutant spec {spec:?} (want file:line[:col])"))?
        .to_string();
    let line = parts
        .next()
        .with_context(|| format!("invalid mutant spec {spec:?} (want file:line[:col])"))?
        .parse::<u32>()
        .with_context(|| format!("invalid line in {spec:?}"))?;
    let col = match parts.next() {
        Some(c) => Some(
            c.parse::<u32>()
                .with_context(|| format!("invalid col in {spec:?}"))?,
        ),
        None => None,
    };
    if parts.next().is_some() {
        bail!("invalid mutant spec {spec:?} (want file:line[:col])");
    }
    Ok((path, line, col))
}

/// Minimal unified-ish diff: print lines, marking changed ones.
fn print_diff(orig: &str, mutated: &str) {
    let o: Vec<&str> = orig.lines().collect();
    let m: Vec<&str> = mutated.lines().collect();
    let n = o.len().max(m.len());
    for i in 0..n {
        let ol = o.get(i).copied().unwrap_or("");
        let ml = m.get(i).copied().unwrap_or("");
        if ol == ml {
            println!("  {:>4}  {}", i + 1, ol);
        } else {
            println!("  {:>4} - {}", i + 1, ol);
            println!("  {:>4} + {}", i + 1, ml);
        }
    }
}

/// The pytest plugin that applies a mutation on import, embedded at build time.
const PLUGIN_SRC: &str = include_str!("../hook/muta_plugin.py");

/// Write the embedded plugin to `<root>/.muta/hook/` (skipped by the source
/// scan) and return that directory for PYTHONPATH.
fn install_plugin(root: &Path) -> Result<PathBuf> {
    let dir = root.join(".muta").join("hook");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let path = dir.join("muta_plugin.py");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(PLUGIN_SRC) {
        std::fs::write(&path, PLUGIN_SRC).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(dir)
}

fn run(
    cli: &Cli,
    root: &Path,
    operators: &[Operator],
    test_args: Vec<String>,
    jobs: usize,
    sources: &HashMap<Arc<str>, SourceFile>,
) -> Result<()> {
    let obs = RunObserver::start(root, cli.timeout.unwrap_or(30), cli.progress)?;
    let res = run_inner(cli, root, operators, test_args, jobs, sources, &obs);
    if let Err(e) = &res {
        obs.fail(&format!("{e:#}"));
    }
    res
}

fn run_inner(
    cli: &Cli,
    root: &Path,
    operators: &[Operator],
    test_args: Vec<String>,
    jobs: usize,
    sources: &HashMap<Arc<str>, SourceFile>,
    obs: &Arc<RunObserver>,
) -> Result<()> {
    let t0 = Instant::now();
    // 1. Generate mutants (AST parse once per file).
    let mut mutants: Vec<Mutant> = Vec::new();
    for sf in sources.values() {
        let ms = muta_engine::mutate::collect_mutants(sf, operators)?;
        mutants.extend(ms);
    }
    // Mutant ids are per-file (collect_mutants starts each file at 0); the
    // runner, plans map and cache match outcomes by id, so renumber globally
    // after concatenation — otherwise ids collide across files and mutants
    // get the wrong plan (or the wrong cached verdict).
    for (i, m) in mutants.iter_mut().enumerate() {
        m.id = i as u64;
    }
    let gen_elapsed = t0.elapsed();
    obs.set_total(mutants.len());
    obs.phase("cache");
    eprintln!(
        "generated {} mutants in {} files ({:.2?})",
        mutants.len(),
        sources.len(),
        gen_elapsed
    );

    // 2. Cache lookup.
    let mut cache = if cli.no_cache {
        Cache::disabled()
    } else {
        Cache::open(root, &test_args)
    };
    let mut to_run: Vec<Mutant> = Vec::new();
    let mut cached_outcomes: Vec<MutantOutcome> = Vec::new();
    for m in &mutants {
        let sf = match sources.get(&m.path) {
            Some(sf) => sf,
            None => continue,
        };
        let key = edit_key(m.start, m.end, &m.replacement);
        if let Some(entry) = cache.get(&sf.bytes, &key) {
            let outcome = MutantOutcome {
                mutant_id: m.id,
                path: m.path.to_string(),
                line: m.line,
                col: m.col,
                operator: format!("{:?}", m.operator),
                verdict: entry.verdict.clone(),
                detail: entry.detail.clone(),
            };
            obs.cached(&outcome);
            cached_outcomes.push(outcome);
        } else {
            to_run.push(m.clone());
        }
    }
    eprintln!(
        "cache: {} hit, {} to run",
        cached_outcomes.len(),
        to_run.len()
    );

    // 3. Run mutants.
    // The pytest plugin ships inside the binary, so it can never be missing
    // or out of step with the engine (a stale plugin next to a newer binary
    // once meant mutations silently not applying). --hook-dir overrides it,
    // for developing the plugin itself.
    let hook_dir = match &cli.hook_dir {
        Some(d) => {
            if !d.join("muta_plugin.py").exists() {
                anyhow::bail!("muta_plugin.py not found in {d:?}");
            }
            d.canonicalize().unwrap_or_else(|_| d.clone())
        }
        None => install_plugin(root)?,
    };
    let cfg = RunConfig {
        test_args: test_args.clone(),
        python: cli.python.clone().unwrap_or_else(|| "python3".to_string()),
        timeout_secs: cli.timeout.unwrap_or(30),
        adaptive_timeout: cli.timeout.is_none(),
        jobs,
        worker_mode: !cli.no_worker,
        direct_exec: !cli.no_direct,
        select_tests: !cli.no_select,
        hook_dir,
    };
    let runner = Runner::new(root, cfg).with_observer(obs.clone());
    obs.phase("run");
    let t1 = Instant::now();
    let mut outcomes = runner.run(&to_run, sources)?;
    let run_elapsed = t1.elapsed();
    outcomes.extend(cached_outcomes);

    // 4. Update cache. Match outcomes to mutants by mutant_id (runner may
    // reorder within batches).
    let outcome_by_id: std::collections::HashMap<u64, &MutantOutcome> =
        outcomes.iter().map(|o| (o.mutant_id, o)).collect();
    for m in &to_run {
        let o = match outcome_by_id.get(&m.id) {
            Some(o) => *o,
            None => continue,
        };
        let sf = match sources.get(&m.path) {
            Some(sf) => sf,
            None => continue,
        };
        let key = edit_key(m.start, m.end, &m.replacement);
        cache.put(
            &sf.bytes,
            &key,
            muta_engine::cache::CacheEntry {
                verdict: o.verdict.clone(),
                detail: o.detail.clone(),
                ts: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            },
        );
    }
    cache.flush()?;

    // 5. Report.
    let killed = outcomes
        .iter()
        .filter(|o| o.verdict == TestVerdict::Killed)
        .count();
    let survived = outcomes
        .iter()
        .filter(|o| o.verdict == TestVerdict::Survived)
        .count();
    let timeout = outcomes
        .iter()
        .filter(|o| o.verdict == TestVerdict::Timeout)
        .count();
    let error = outcomes
        .iter()
        .filter(|o| o.verdict == TestVerdict::Error)
        .count();
    let total = outcomes.len();
    let score = if total == 0 {
        0.0
    } else {
        (killed + error + timeout) as f64 / total as f64
    };

    let report = serde_json::json!({
        "total": total,
        "killed": killed,
        "survived": survived,
        "timeout": timeout,
        "error": error,
        "score": score,
        "elapsed_secs": t0.elapsed().as_secs_f64(),
        "gen_secs": gen_elapsed.as_secs_f64(),
        "run_secs": run_elapsed.as_secs_f64(),
        "survivors": outcomes.iter().filter(|o| o.verdict == TestVerdict::Survived)
            .map(|o| serde_json::json!({
                "path": o.path, "line": o.line, "col": o.col, "operator": o.operator,
            })).collect::<Vec<_>>(),
        "errored": outcomes.iter().filter(|o| o.verdict == TestVerdict::Error)
            .map(|o| serde_json::json!({
                "path": o.path, "line": o.line, "col": o.col, "operator": o.operator,
                "detail": o.detail,
            })).collect::<Vec<_>>(),
    });

    if let Some(path) = &cli.json {
        std::fs::write(path, serde_json::to_vec_pretty(&report)?)?;
    }
    std::fs::create_dir_all(root.join(".muta"))?;
    std::fs::write(
        root.join(".muta").join("report.json"),
        serde_json::to_vec_pretty(&report)?,
    )?;

    obs.finish(&report);
    print_report_table(&report);
    Ok(())
}

/// Human-readable mutation report table, shared by `run` and `report`.
fn print_report_table(report: &serde_json::Value) {
    let get = |k: &str| report[k].as_u64().unwrap_or(0) as usize;
    let total = get("total");
    let killed = get("killed");
    let survived = get("survived");
    let timeout = get("timeout");
    let error = get("error");
    let score = report["score"].as_f64().unwrap_or(0.0);
    let gen_secs = report["gen_secs"].as_f64().unwrap_or(0.0);
    let run_secs = report["run_secs"].as_f64().unwrap_or(0.0);
    let elapsed = report["elapsed_secs"].as_f64().unwrap_or(0.0);
    let pct = |n: usize| {
        if total == 0 {
            0.0
        } else {
            n as f64 * 100.0 / total as f64
        }
    };
    println!();
    println!("  muta mutation report");
    println!("  {}", "-".repeat(46));
    println!("  {:<10} {:>6} {:>8}", "verdict", "count", "share");
    println!("  {:<10} {:>6} {:>7.1}%", "killed", killed, pct(killed));
    println!(
        "  {:<10} {:>6} {:>7.1}%",
        "survived",
        survived,
        pct(survived)
    );
    println!("  {:<10} {:>6} {:>7.1}%", "timeout", timeout, pct(timeout));
    println!("  {:<10} {:>6} {:>7.1}%", "error", error, pct(error));
    println!("  {}", "-".repeat(46));
    println!("  score {:.2}% ({total} mutants)", score * 100.0);
    println!(
        "  gen {:.2}s  run {:.2}s  total {:.2}s",
        gen_secs, run_secs, elapsed
    );
    let survivors = report["survivors"].as_array();
    if let Some(survivors) = survivors.filter(|s| !s.is_empty()) {
        println!();
        println!("  survivors (mutants your tests did not kill):");
        println!("  {:<28} {:>5} {:>5}  operator", "location", "line", "col");
        for o in survivors.iter().take(20) {
            println!(
                "  {:<28} {:>5} {:>5}  {}",
                o["path"].as_str().unwrap_or("?"),
                o["line"].as_u64().unwrap_or(0),
                o["col"].as_u64().unwrap_or(0),
                o["operator"].as_str().unwrap_or("?"),
            );
        }
        if survivors.len() > 20 {
            println!(
                "  ... and {} more (see .muta/report.json)",
                survivors.len() - 20
            );
        }
    }
    let errored = report["errored"].as_array();
    if let Some(errored) = errored.filter(|e| !e.is_empty()) {
        println!();
        println!("  errored mutants (could not be executed — check these):");
        println!("  {:<28} {:>5} {:>5}  operator", "location", "line", "col");
        for o in errored.iter().take(20) {
            println!(
                "  {:<28} {:>5} {:>5}  {}",
                o["path"].as_str().unwrap_or("?"),
                o["line"].as_u64().unwrap_or(0),
                o["col"].as_u64().unwrap_or(0),
                o["operator"].as_str().unwrap_or("?"),
            );
        }
        if errored.len() > 20 {
            println!(
                "  ... and {} more (see .muta/report.json)",
                errored.len() - 20
            );
        }
    }
}
