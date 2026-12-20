//! Streaming execution-log capture with secret redaction.
//!
//! Output is redacted before it reaches any sink (log file, preview tail or
//! outcome), with a bounded holdback so secrets split across stream chunks
//! are still matched. Memory use is bounded regardless of total output size.

use std::fs::File;
use std::io::Write;
use std::path::Path;

use crate::error::Result;
use crate::executor::is_permission_denied;

/// Replacement written in place of any resolved machine secret value.
pub const REDACTED: &str = "[REDACTED]";

/// Preview size retained for the SQLite `executor_output_tail` column.
pub const PREVIEW_MAX_BYTES: usize = 8000;
/// Keep a few extra bytes so the preview bound can respect UTF-8 boundaries.
const TAIL_KEEP_BYTES: usize = PREVIEW_MAX_BYTES + 8;

/// Streaming redactor that replaces resolved secret values in an ordered
/// stream of bytes. It holds back at most `longest_secret - 1` bytes so a
/// secret split across consecutive chunks is never emitted unredacted.
pub struct StreamRedactor {
    secrets: Vec<Vec<u8>>,
    max_len: usize,
    pending: Vec<u8>,
}

impl StreamRedactor {
    pub fn new<'a>(secret_values: impl IntoIterator<Item = &'a str>) -> Self {
        let mut secrets: Vec<Vec<u8>> = secret_values
            .into_iter()
            .filter(|value| !value.is_empty())
            .map(|value| value.as_bytes().to_vec())
            .collect();
        // Longest first so a secret that is a prefix of another is not
        // partially replaced before the longer match is considered.
        secrets.sort_by(|a, b| b.len().cmp(&a.len()));
        secrets.dedup();
        let max_len = secrets.first().map(|s| s.len()).unwrap_or(0);
        Self {
            secrets,
            max_len,
            pending: Vec::new(),
        }
    }

    /// Feed one observed output chunk and return the redacted bytes that are
    /// safe to persist/display now.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.secrets.is_empty() {
            return chunk.to_vec();
        }
        self.pending.extend_from_slice(chunk);
        let holdback = self.max_len - 1;
        if self.pending.len() <= holdback {
            return Vec::new();
        }
        let emit_limit = self.pending.len() - holdback;
        self.process(Some(emit_limit))
    }

    /// Flush and redact all remaining held-back bytes at end of stream.
    pub fn finish(&mut self) -> Vec<u8> {
        if self.secrets.is_empty() {
            return std::mem::take(&mut self.pending);
        }
        self.process(None)
    }

    fn process(&mut self, emit_limit: Option<usize>) -> Vec<u8> {
        let mut out = Vec::new();
        let len = self.pending.len();
        let mut i = 0;
        while i < len {
            if let Some(matched) = self.match_len_at(i) {
                out.extend_from_slice(REDACTED.as_bytes());
                i += matched;
                continue;
            }
            if let Some(limit) = emit_limit {
                if i >= limit {
                    break;
                }
            }
            out.push(self.pending[i]);
            i += 1;
        }
        self.pending.drain(..i);
        out
    }

    fn match_len_at(&self, pos: usize) -> Option<usize> {
        let rest = &self.pending[pos..];
        for secret in &self.secrets {
            if rest.starts_with(secret) {
                return Some(secret.len());
            }
        }
        None
    }
}

/// Bounded trailing window producing the existing 8,000-byte preview.
pub struct RollingTail {
    buf: Vec<u8>,
    total: usize,
}

impl RollingTail {
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            total: 0,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total += bytes.len();
        self.buf.extend_from_slice(bytes);
        if self.buf.len() > TAIL_KEEP_BYTES {
            let drop = self.buf.len() - TAIL_KEEP_BYTES;
            self.buf.drain(..drop);
        }
    }

    /// Equivalent to `tail(full_text, 8000)` without retaining full output.
    pub fn preview(&self) -> String {
        if self.total <= PREVIEW_MAX_BYTES {
            return String::from_utf8_lossy(&self.buf).into_owned();
        }
        let keep = PREVIEW_MAX_BYTES.min(self.buf.len());
        let mut start = self.buf.len() - keep;
        while start < self.buf.len() && (self.buf[start] & 0xC0) == 0x80 {
            start += 1;
        }
        format!("…{}", String::from_utf8_lossy(&self.buf[start..]))
    }
}

impl Default for RollingTail {
    fn default() -> Self {
        Self::new()
    }
}

/// Result of capturing one executor run.
#[derive(Debug, Clone, Default)]
pub struct CapturedOutput {
    pub preview: String,
    pub permission_denied: bool,
}

/// Incremental sink: redacts chunks, persists them, and tracks the bounded
/// preview plus permission-denial detection.
pub struct LogCapture {
    redactor: StreamRedactor,
    tail: RollingTail,
    scanner: Vec<u8>,
    file: Option<File>,
    permission_denied: bool,
}

impl LogCapture {
    pub fn create<'a>(
        path: &Path,
        secret_values: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self> {
        Self::open(path, secret_values, false)
    }

    /// Open the task log in append mode for repair attempts, preserving the
    /// output of earlier attempts.
    pub fn create_append<'a>(
        path: &Path,
        secret_values: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self> {
        Self::open(path, secret_values, true)
    }

    fn open<'a>(
        path: &Path,
        secret_values: impl IntoIterator<Item = &'a str>,
        append: bool,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = if append {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?
        } else {
            File::create(path)?
        };
        Ok(Self {
            redactor: StreamRedactor::new(secret_values),
            tail: RollingTail::new(),
            scanner: Vec::new(),
            file: Some(file),
            permission_denied: false,
        })
    }

    pub fn ingest(&mut self, chunk: &[u8]) {
        let redacted = self.redactor.push(chunk);
        self.emit(&redacted);
    }

    pub fn finish(mut self) -> CapturedOutput {
        let remaining = self.redactor.finish();
        self.emit(&remaining);
        if let Some(file) = &mut self.file {
            if let Err(e) = file.flush() {
                tracing::warn!("task log flush failed: {e}");
            }
        }
        CapturedOutput {
            preview: self.tail.preview(),
            permission_denied: self.permission_denied,
        }
    }

    fn emit(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.tail.push(bytes);
        self.scanner.extend_from_slice(bytes);
        if is_permission_denied(&String::from_utf8_lossy(&self.scanner)) {
            self.permission_denied = true;
        }
        // Keep enough trailing bytes to detect a phrase split across chunks.
        if self.scanner.len() > 512 {
            let drop = self.scanner.len() - 256;
            self.scanner.drain(..drop);
        }
        if let Some(file) = &mut self.file {
            if let Err(e) = file.write_all(bytes) {
                tracing::warn!("task log write failed: {e}");
                self.file = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_across_chunk_boundaries() {
        let secret = "super-secret-value";
        let mut redactor = StreamRedactor::new([secret]);
        let mut out = Vec::new();
        for part in ["before super-", "secret-", "value after"] {
            out.extend_from_slice(&redactor.push(part.as_bytes()));
        }
        out.extend_from_slice(&redactor.finish());
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "before [REDACTED] after");
        assert!(!text.contains(secret));
    }

    #[test]
    fn redacts_multiple_and_prefix_overlapping_secrets() {
        let mut redactor = StreamRedactor::new(["abc", "abcdef"]);
        let mut out = redactor.push(b"x abcdef y abc z");
        out.extend_from_slice(&redactor.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "x [REDACTED] y [REDACTED] z");
    }

    #[test]
    fn rolling_tail_matches_existing_tail_semantics() {
        let mut tail = RollingTail::new();
        let text = "a".repeat(9000);
        tail.push(text.as_bytes());
        let p = tail.preview();
        assert!(p.starts_with('…'));
        assert_eq!(p.len(), PREVIEW_MAX_BYTES + '…'.len_utf8());

        let mut short = RollingTail::new();
        short.push(b"small");
        assert_eq!(short.preview(), "small");
    }

    #[test]
    fn capture_redacts_file_and_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("TASK-001.log");
        let mut capture = LogCapture::create(&path, ["secret-value"]).unwrap();
        capture.ingest(b"hello secret-");
        capture.ingest(b"value world");
        let captured = capture.finish();
        let file = std::fs::read_to_string(&path).unwrap();
        assert_eq!(file, "hello [REDACTED] world");
        assert_eq!(captured.preview, "hello [REDACTED] world");
        assert!(!file.contains("secret-value"));
    }
}
