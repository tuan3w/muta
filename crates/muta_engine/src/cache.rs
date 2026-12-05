//! Persistent verdict cache.
//!
//! Key = (source file content hash, test-set fingerprint, mutant edit).
//! Value = verdict. A rerun after touching one file only executes mutants
//! whose file content changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::runner::{TestVerdict, content_hash, project_fingerprint};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheEntry {
    pub verdict: TestVerdict,
    pub detail: String,
    /// unix seconds
    pub ts: u64,
}

#[derive(Debug, Default)]
pub struct Cache {
    path: PathBuf,
    tests_fp: String,
    /// file content hash -> cached per-mutant verdicts keyed by edit string
    entries: HashMap<String, HashMap<String, CacheEntry>>,
    dirty: bool,
}

impl Cache {
    pub fn open(root: &Path, test_args: &[String]) -> Self {
        let path = root.join(".muta").join("cache.json");
        let tests_fp = project_fingerprint(root, test_args);
        let mut cache = Self {
            path,
            tests_fp,
            entries: HashMap::new(),
            dirty: false,
        };
        if let Ok(bytes) = std::fs::read(&cache.path)
            && let Ok(saved) = serde_json::from_slice::<SavedCache>(&bytes)
            && saved.tests_fp == cache.tests_fp
        {
            cache.entries = saved.entries;
        }
        cache
    }

    /// A cache that never reads or writes verdicts (`--no-cache`).
    pub fn disabled() -> Self {
        Self {
            path: PathBuf::new(),
            tests_fp: String::new(),
            entries: HashMap::new(),
            dirty: false,
        }
    }

    fn is_disabled(&self) -> bool {
        self.path.as_os_str().is_empty()
    }

    pub fn tests_fingerprint(&self) -> &str {
        &self.tests_fp
    }

    pub fn get(&self, file_bytes: &[u8], edit: &str) -> Option<&CacheEntry> {
        if self.is_disabled() {
            return None;
        }
        let fh = content_hash(file_bytes);
        self.entries.get(&fh)?.get(edit)
    }

    pub fn put(&mut self, file_bytes: &[u8], edit: &str, entry: CacheEntry) {
        let fh = content_hash(file_bytes);
        self.entries
            .entry(fh)
            .or_default()
            .insert(edit.to_string(), entry);
        self.dirty = true;
    }

    pub fn flush(&mut self) -> std::io::Result<()> {
        if self.is_disabled() || !self.dirty {
            self.dirty = false;
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let saved = SavedCache {
            tests_fp: self.tests_fp.clone(),
            entries: self.entries.clone(),
        };
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(&saved)?)?;
        std::fs::rename(&tmp, &self.path)?;
        self.dirty = false;
        Ok(())
    }

    /// Drop entries for files no longer present (housekeeping).
    pub fn retain_files(&mut self, present: &[String]) {
        // entries keyed by content hash cannot be matched to paths; skip.
        let _ = present;
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedCache {
    tests_fp: String,
    entries: HashMap<String, HashMap<String, CacheEntry>>,
}

/// Canonical edit string for a mutant: "start:end:base64(replacement)".
pub fn edit_key(start: usize, end: usize, replacement: &[u8]) -> String {
    use base64ish::encode;
    format!("{start}:{end}:{}", encode(replacement))
}

mod base64ish {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    pub fn encode(data: &[u8]) -> String {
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
}
