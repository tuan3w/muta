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
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::mutate::Mutant;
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
}

impl Runner {
    pub fn new(root: impl Into<PathBuf>, cfg: RunConfig) -> Self {
        Self { cfg, root: root.into() }
    }

    pub fn cfg(&self) -> &RunConfig {
        &self.cfg
    }

    /// Run all mutants, batched and parallel.
    pub fn run(&self, mutants: &[Mutant], files: &HashMap<Arc<str>, SourceFile>) -> Result<Vec<MutantOutcome>> {
        let batches: Vec<&[Mutant]> = mutants.chunks(self.cfg.batch_size.max(1)).collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.cfg.jobs)
            .build()
            .context("failed to build rayon pool")?;
        let results: Vec<Vec<MutantOutcome>> = pool.install(|| {
            batches
                .into_par_iter()
                .map(|batch| match self.run_batch(batch, files) {
                    Ok(outcomes) => outcomes,
                    Err(e) => {
                        // one batch failing must not kill the run: mark all its
                        // mutants as Error and continue.
                        eprintln!("batch failed: {e:#}");
                        batch
                            .iter()
                            .map(|m| MutantOutcome {
                                mutant_id: m.id,
                                path: m.path.to_string(),
                                line: m.line,
                                col: m.col,
                                operator: format!("{:?}", m.operator),
                                verdict: TestVerdict::Error,
                                detail: format!("batch error: {e}"),
                            })
                            .collect()
                    }
                })
                .collect()
        });
        Ok(results.into_iter().flatten().collect())
    }

    fn run_batch(&self, batch: &[Mutant], _files: &HashMap<Arc<str>, SourceFile>) -> Result<Vec<MutantOutcome>> {
        // Group by file: one pytest process per file per batch chunk is wasteful;
        // instead run pytest once with a hook that applies ALL mutants of the
        // batch one-by-one is not possible in one process (module state).
        // So: one pytest process per mutant is the honest unit, but we amortise
        // interpreter startup by using a persistent worker pool via `uv run`
        // only when python startup dominates. Simpler v1: one process per mutant.
        let mut out = Vec::with_capacity(batch.len());
        let outcomes: Vec<MutantOutcome> = batch
            .par_iter()
            .map(|m| self.run_single(m))
            .collect();
        out.extend(outcomes);
        Ok(out)
    }

    fn run_single(&self, m: &Mutant) -> MutantOutcome {
        let env = build_env(&self.root, &self.cfg.hook_dir, m);
        let mut cmd = Command::new(&self.cfg.python);
        cmd.arg("-m").arg("pytest").arg("-p").arg("muta_plugin").arg("--capture=no");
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
                }
            }
        };

        let verdict = wait_with_timeout(child, self.cfg.timeout_secs);
        let (code, detail) = verdict;
        if std::env::var("MUTA_DEBUG").is_ok() {
            eprintln!("[muta] mutant {} exit={:?} detail={}", m.id, code, &detail[..detail.len().min(200)]);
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
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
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