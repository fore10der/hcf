//! Streaming execution-log redaction and bounded output preview.
//!
//! Output is redacted before it reaches any sink (SQLite event storage,
//! preview tail or outcome), with a bounded holdback so secrets split across
//! stream chunks are still matched. Memory use is bounded regardless of total
//! output size.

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

    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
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

/// Replace every resolved secret value in a complete text fragment.
pub fn redact_text<'a>(
    secret_values: impl IntoIterator<Item = &'a str>,
    text: &str,
) -> String {
    let mut redactor = StreamRedactor::new(secret_values);
    if redactor.is_empty() {
        return text.to_string();
    }
    let mut bytes = redactor.push(text.as_bytes());
    bytes.extend_from_slice(&redactor.finish());
    String::from_utf8_lossy(&bytes).into_owned()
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

/// Bounded redacting preview sink for one executor run.
pub struct OutputPreview {
    redactor: StreamRedactor,
    tail: RollingTail,
    scanner: Vec<u8>,
    permission_denied: bool,
}

impl OutputPreview {
    pub fn new<'a>(secret_values: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            redactor: StreamRedactor::new(secret_values),
            tail: RollingTail::new(),
            scanner: Vec::new(),
            permission_denied: false,
        }
    }

    /// Feed observed (unredacted) output bytes into the preview.
    pub fn feed(&mut self, chunk: &[u8]) {
        let redacted = self.redactor.push(chunk);
        self.emit(&redacted);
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
    }

    pub fn finish(mut self) -> CapturedOutput {
        let remaining = self.redactor.finish();
        self.emit(&remaining);
        CapturedOutput {
            preview: self.tail.preview(),
            permission_denied: self.permission_denied,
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
    fn preview_redacts_split_secret_and_detects_permission_denial() {
        let mut preview = OutputPreview::new(["secret-value"]);
        preview.feed(b"hello secret-");
        preview.feed(b"value world");
        preview.feed(b" operation not permitted");
        let captured = preview.finish();
        assert_eq!(captured.preview, "hello [REDACTED] world operation not permitted");
        assert!(captured.permission_denied);
        assert!(!captured.preview.contains("secret-value"));
    }
}
