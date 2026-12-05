//! Byte-offset source handling. Mutants are (start, end, replacement) byte
//! ranges into the original UTF-8 source; applying one is a single slice +
//! concat, never a reparse.

use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct SourceFile {
    pub path: Arc<str>,
    /// The file contents as bytes; kept so ranges stay valid even for
    /// non-ASCII sources (tree-sitter reports byte offsets).
    pub bytes: Arc<Vec<u8>>,
}

impl SourceFile {
    pub fn new(path: impl Into<Arc<str>>, bytes: Vec<u8>) -> Self {
        Self {
            path: path.into(),
            bytes: bytes.into(),
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Apply a single byte-range replacement.
    pub fn apply(&self, start: usize, end: usize, replacement: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len() + replacement.len());
        out.extend_from_slice(&self.bytes[..start]);
        out.extend_from_slice(replacement);
        out.extend_from_slice(&self.bytes[end..]);
        out
    }

    pub fn apply_many(&self, edits: &[(usize, usize, &[u8])]) -> Vec<u8> {
        if edits.is_empty() {
            return self.bytes.to_vec();
        }
        // Edits within one file never overlap for our operators; sort anyway
        // so the code stays correct if a future operator overlaps.
        let mut sorted: Vec<&(usize, usize, &[u8])> = edits.iter().collect();
        sorted.sort_by_key(|e| e.0);
        let mut out = Vec::with_capacity(self.len() + 16);
        let mut pos = 0usize;
        for &(start, end, rep) in &sorted {
            out.extend_from_slice(&self.bytes[pos..*start]);
            out.extend_from_slice(rep);
            pos = *end;
        }
        out.extend_from_slice(&self.bytes[pos..]);
        out
    }
}
