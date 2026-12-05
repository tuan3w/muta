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

#[derive(Parser)]
#[command(name = "muta", version, about = "AST-driven Python mutation testing, built for speed")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,

    /// Project root (default: cwd).
    #[arg(long, global = true, default_value = ".")]
    root: PathBuf,

    /// Python interpreter to run tests with.
    #[arg(long, global = true, default_value = "python3")]
    python: String,

    /// Test directory or file(s) passed to pytest.
    #[arg(long, global = true, num_args = 1..)]
    tests: Vec<String>,

    /// Per-mutant timeout in seconds.
    #[arg(long, global = true, default_value_t = 30)]
    timeout: u64,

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

    /// Directory containing muta_plugin.py (pytest plugin for mutation).
    #[arg(long, global = true)]
    hook_dir: Option<PathBuf>,

    /// Output JSON report to this file.
    #[arg(long, global = true)]
    json: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Generate mutants and run the test suite against each.
    Run,
    /// Generate mutants only (no test execution).
    Mutants,
    /// Print the last saved report.
    Report,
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

fn collect_python_files(root: &Path, exclude: &[String], exclude_tests: bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for entry in WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(name.as_ref(), ".git" | ".venv" | "venv" | "target" | "__pycache__" | ".muta" | "mutants" | "node_modules")
        })
    {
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
            let is_test = name.starts_with("test_") || name.ends_with("_test.py") || rel.starts_with("tests/") || rel.starts_with("test/");
            if is_test {
                continue;
            }
        }
        out.push(entry.path().to_path_buf());
    }
    Ok(out)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = cli.root.canonicalize()?;
    let operators = parse_operators(&cli.operators)?;
    let test_args = if cli.tests.is_empty() {
        vec!["tests".to_string(), "-q".to_string()]
    } else {
        cli.tests.clone()
    };
    let jobs = cli.jobs.unwrap_or_else(num_cpus::get);

    let files = collect_python_files(&root, &cli.exclude, !cli.no_exclude_tests)?;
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
            for (_, sf) in &sources {
                let ms = muta_engine::mutate::collect_mutants(sf, &operators)?;
                total += ms.len();
                all.extend(ms);
            }
            all.sort_by_key(|m| (m.path.to_string(), m.line, m.col));
            for m in &all {
                println!("{}:{}:{} {:?} {:?}..{:?}", m.path, m.line, m.col, m.operator, m.start, m.end);
            }
            eprintln!("{} mutants across {} files", total, sources.len());
            Ok(())
        }
        Cmd::Report => {
            let path = root.join(".muta").join("report.json");
            let bytes = std::fs::read(&path).context("no report found; run `muta run` first")?;
            let report: serde_json::Value = serde_json::from_slice(&bytes)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Cmd::Run => run(&cli, &root, &operators, test_args, jobs, &sources),
    }
}

fn run(
    cli: &Cli,
    root: &Path,
    operators: &[Operator],
    test_args: Vec<String>,
    jobs: usize,
    sources: &HashMap<Arc<str>, SourceFile>,
) -> Result<()> {
    let t0 = Instant::now();
    // 1. Generate mutants (AST parse once per file).
    let mut mutants: Vec<Mutant> = Vec::new();
    for (_, sf) in sources {
        let ms = muta_engine::mutate::collect_mutants(sf, operators)?;
        mutants.extend(ms);
    }
    mutants.sort_by_key(|m| (m.path.to_string(), m.line, m.col));
    let gen_elapsed = t0.elapsed();
    eprintln!(
        "generated {} mutants in {} files ({:.2?})",
        mutants.len(),
        sources.len(),
        gen_elapsed
    );

    // 2. Cache lookup.
    let mut cache = if cli.no_cache {
        Cache::open(root, &test_args)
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
            cached_outcomes.push(MutantOutcome {
                mutant_id: m.id,
                path: m.path.to_string(),
                line: m.line,
                col: m.col,
                operator: format!("{:?}", m.operator),
                verdict: entry.verdict.clone(),
                detail: entry.detail.clone(),
            });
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
    // Locate the pytest plugin dir: explicit flag > next to exe > source tree.
    let exe_dir = std::env::current_exe()?.parent().unwrap_or(Path::new(".")).to_path_buf();
    let hook_dir = cli.hook_dir.clone().unwrap_or_else(|| {
        [
            exe_dir.join("hook"),
            exe_dir.join("..").join("hook"),
            PathBuf::from("hook"),
        ]
        .into_iter()
        .find(|p| p.join("muta_plugin.py").exists())
        .unwrap_or_else(|| exe_dir.join("hook"))
    });
    if !hook_dir.join("muta_plugin.py").exists() {
        anyhow::bail!("muta_plugin.py not found in {:?}; pass --hook-dir <path>", hook_dir);
    }
    let hook_dir = hook_dir.canonicalize().unwrap_or(hook_dir);
    let cfg = RunConfig {
        test_args: test_args.clone(),
        python: cli.python.clone(),
        timeout_secs: cli.timeout,
        batch_size: usize::MAX,
        jobs,
        worker_mode: !cli.no_worker,
        direct_exec: !cli.no_direct,
        hook_dir,
    };
    let runner = Runner::new(root, cfg);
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
    let killed = outcomes.iter().filter(|o| o.verdict == TestVerdict::Killed).count();
    let survived = outcomes.iter().filter(|o| o.verdict == TestVerdict::Survived).count();
    let timeout = outcomes.iter().filter(|o| o.verdict == TestVerdict::Timeout).count();
    let error = outcomes.iter().filter(|o| o.verdict == TestVerdict::Error).count();
    let total = outcomes.len();
    let score = if total == 0 { 0.0 } else { (killed + error + timeout) as f64 / total as f64 };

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
    });

    if let Some(path) = &cli.json {
        std::fs::write(path, serde_json::to_vec_pretty(&report)?)?;
    }
    std::fs::create_dir_all(root.join(".muta"))?;
    std::fs::write(root.join(".muta").join("report.json"), serde_json::to_vec_pretty(&report)?)?;

    println!("muta: {total} mutants, score {score:.4}");
    println!("  killed {killed}, survived {survived}, timeout {timeout}, error {error}");
    println!("  gen {:.2}s, run {:.2}s, total {:.2}s", gen_elapsed.as_secs_f64(), run_elapsed.as_secs_f64(), t0.elapsed().as_secs_f64());
    if survived > 0 {
        println!("  survivors:");
        for o in outcomes.iter().filter(|o| o.verdict == TestVerdict::Survived).take(20) {
            println!("    {}:{}:{} {:?}", o.path, o.line, o.col, o.operator);
        }
        if survived > 20 {
            println!("    ... and {} more", survived - 20);
        }
    }
    Ok(())
}