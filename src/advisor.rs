//! Independent Advisor review protocol: mandate and prompt construction,
//! structured response parsing/validation, and candidate snapshot/identity
//! helpers bound to the actual working-tree content.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::error::{FactoryError, Result};
use crate::git::Git;
use crate::storage::{AdvisorDecision, AdvisorFinding};
use crate::validation::ValidationReport;

/// Content identity token used to bind review decisions to the actual
/// candidate (including untracked files) and specification.
pub fn content_hash(bytes: &[u8]) -> String {
    let mut hash = Fnv128::new();
    hash.update(bytes);
    hash.finish()
}

struct Fnv128 {
    hash: u128,
}

impl Fnv128 {
    fn new() -> Self {
        Self {
            hash: 0x6c62272e07bb014262b821756295c58d,
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.hash ^= u128::from(*byte);
            self.hash = self.hash.wrapping_mul(0x0000000001000000000000000000013B);
        }
    }

    fn finish(&self) -> String {
        format!("{:032x}", self.hash)
    }
}

#[derive(Debug, Clone)]
pub struct CandidateCapture {
    pub identity: String,
    pub diff: String,
    pub paths: Vec<String>,
    pub snapshot_dir: Option<PathBuf>,
}

fn snapshot_target(dir: &Path, rel: &str) -> Option<PathBuf> {
    let path = Path::new(rel);
    if path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(dir.join(path))
}

fn write_snapshot(dir: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let Some(target) = snapshot_target(dir, rel) else {
        return Ok(());
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&target, bytes).map_err(|e| {
        FactoryError::user(format!(
            "cannot write advisor snapshot {}: {e}",
            target.display()
        ))
    })
}

fn append_untracked_diff(out: &mut String, rel: &str, bytes: &[u8]) {
    if !out.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&format!("diff --untracked a/{rel} b/{rel}\n"));
    out.push_str(&format!("--- /dev/null\n+++ b/{rel}\n"));
    match std::str::from_utf8(bytes) {
        Ok(text) if bytes.len() <= 200_000 => {
            for line in text.lines() {
                out.push('+');
                out.push_str(line);
                out.push('\n');
            }
            if text.is_empty() {
                out.push_str("(empty file)\n");
            }
        }
        _ => {
            out.push_str(&format!(
                "binary or large untracked file ({} bytes)\n",
                bytes.len()
            ));
        }
    }
}

/// Capture the current candidate relative to its starting revision, hash
/// its full content (including new files), and optionally save a snapshot
/// of every changed/untracked file for later change comparison.
pub async fn capture_candidate(
    git: &Git,
    worktree: &Path,
    base_rev: &str,
    snapshot_dir: Option<&Path>,
) -> Result<CandidateCapture> {
    if let Some(dir) = snapshot_dir {
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(|e| {
                FactoryError::user(format!(
                    "cannot reset advisor snapshot directory {}: {e}",
                    dir.display()
                ))
            })?;
        }
        std::fs::create_dir_all(dir)?;
    }
    let head = git
        .rev_parse(worktree, "HEAD")
        .await
        .unwrap_or_else(|_| base_rev.to_string());
    let paths = git.changed_paths(worktree, base_rev).await?;
    let untracked: BTreeSet<String> = git
        .untracked_paths(worktree)
        .await?
        .into_iter()
        .collect();
    let mut diff = git.diff_against(worktree, base_rev).await?;
    let mut hasher = Fnv128::new();
    hasher.update(b"base:");
    hasher.update(base_rev.as_bytes());
    hasher.update(b"\nhead:");
    hasher.update(head.as_bytes());
    hasher.update(b"\n");
    for path in &paths {
        let full = worktree.join(path);
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        match std::fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(&full).unwrap_or_default();
                let bytes = target.to_string_lossy().into_owned().into_bytes();
                hasher.update(b"link:");
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
                if let Some(dir) = snapshot_dir {
                    write_snapshot(dir, path, &bytes)?;
                }
            }
            Ok(meta) if meta.is_file() => {
                let bytes = std::fs::read(&full).map_err(|e| {
                    FactoryError::user(format!(
                        "cannot read candidate file {}: {e}",
                        full.display()
                    ))
                })?;
                hasher.update(b"file:");
                hasher.update(&(bytes.len() as u64).to_le_bytes());
                hasher.update(&bytes);
                if let Some(dir) = snapshot_dir {
                    write_snapshot(dir, path, &bytes)?;
                }
                if untracked.contains(path) {
                    append_untracked_diff(&mut diff, path, &bytes);
                }
            }
            Ok(_) => {
                hasher.update(b"other");
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                hasher.update(b"deleted");
            }
            Err(e) => {
                return Err(FactoryError::user(format!(
                    "cannot inspect candidate file {}: {e}",
                    full.display()
                )));
            }
        }
    }
    if paths.is_empty() && diff.trim().is_empty() {
        diff.push_str("(no changes)\n");
    }
    Ok(CandidateCapture {
        identity: hasher.finish(),
        diff,
        paths,
        snapshot_dir: snapshot_dir.map(Path::to_path_buf),
    })
}

/// Recompute only the candidate content identity (no snapshot writes) for
/// stale-evidence checks immediately before committing.
pub async fn candidate_identity(git: &Git, worktree: &Path, base_rev: &str) -> Result<String> {
    Ok(capture_candidate(git, worktree, base_rev, None)
        .await?
        .identity)
}

/// Unified changes between the previously reviewed candidate snapshot and
/// the current one.
pub async fn diff_snapshots(git: &Git, previous: &Path, current: &Path) -> Result<String> {
    if !previous.exists() {
        return Ok(String::new());
    }
    git.diff_no_index(previous, current).await.map_err(|e| {
        FactoryError::user(format!("cannot compute changes since prior review: {e}"))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewMode {
    Discovery,
    Verification,
}

impl ReviewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ReviewMode::Discovery => "discovery",
            ReviewMode::Verification => "verification",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    Approve,
    Blockers,
}

impl ReviewVerdict {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReviewVerdict::Approve => "approve",
            ReviewVerdict::Blockers => "blockers",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindingDetails {
    pub basis: Option<String>,
    pub statement: String,
    pub requirement: String,
    pub evidence: String,
    pub location: Option<String>,
    pub consequence: String,
    pub expected: String,
    pub causal_evidence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionDetails {
    pub id: String,
    pub resolved: bool,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiscovery {
    pub verdict: ReviewVerdict,
    pub findings: Vec<FindingDetails>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVerification {
    pub verdict: ReviewVerdict,
    pub decisions: Vec<DecisionDetails>,
    pub regressions: Vec<FindingDetails>,
}

pub enum ParsedReview {
    Discovery(ParsedDiscovery),
    Verification(ParsedVerification),
}

#[derive(Debug, Clone)]
pub struct ReviewPromptInput<'a> {
    pub task_id: &'a str,
    pub specification: &'a str,
    pub project_rules: &'a str,
    pub diff: &'a str,
    pub changes_since_prior: &'a str,
    pub validation: &'a ValidationReport,
    pub has_validation: bool,
    pub read_only_context: &'a str,
    pub round: u32,
    pub max_rounds: u32,
    pub mode: ReviewMode,
    pub open_findings: &'a [AdvisorFinding],
    pub previous_decisions: &'a [AdvisorDecision],
    pub repair_summary: &'a str,
}

const MANDATE: &str = "\
# Independent advisory review mandate

You are an independent, read-only reviewer of the task candidate. Review ONLY the task's changes against its starting revision.

Report a blocking finding ONLY when there is:
1. an unmet explicit requirement or acceptance criterion in the original specification,
2. a demonstrable defect introduced by these changes, or
3. a violation of an explicit project rule.

For every blocking finding you MUST provide:
- the exact violated requirement/statement (preserve the original wording or an unambiguous reference, including for unnumbered Markdown) or the concrete correctness condition,
- specific evidence from the candidate,
- the affected location where applicable,
- the observable consequence, and
- the expected behavior.

Exclude personal preferences, speculative requirements, unrelated pre-existing debt, opportunistic refactoring, and extra functionality. Suggestions never block and never cause repairs. Zero findings is valid: return verdict \"approve\" with an empty findings list.

Do not modify any files. The candidate checkout and original checkout are read-only; only your isolated scratch directory is writable. Review only the task's changes.";

fn validation_summary(report: &ValidationReport, has_validation: bool) -> String {
    if !has_validation || report.skipped {
        return "SKIPPED — no validation commands are configured. No automated checks were executed for this candidate.".to_string();
    }
    let mut out = format!("Verdict: {}\n", report.verdict_str());
    if let Some(failure) = &report.failure {
        if !failure.failed_commands.is_empty() {
            out.push_str(&format!(
                "Failed commands: {}\n",
                failure.failed_commands.join(", ")
            ));
        }
        if !failure.diagnostics.is_empty() {
            out.push_str(&format!("Diagnostics: {}\n", failure.diagnostics));
        }
    }
    for result in &report.results {
        out.push_str(&format!(
            "- `{}` -> {} (exit {})\n",
            result.command,
            result.verdict.as_str(),
            result
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "none".to_string())
        ));
        if let Some(diag) = &result.diagnostic {
            out.push_str(&format!("  {diag}\n"));
        }
    }
    out
}

fn capped(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push_str("\n…[truncated]\n");
        out
    }
}

pub fn build_review_prompt(input: &ReviewPromptInput<'_>) -> String {
    let mut prompt = String::new();
    prompt.push_str(&format!(
        "# Advisory review — task {} — {} (round {} of {})\n\n",
        input.task_id,
        input.mode.as_str(),
        input.round,
        input.max_rounds
    ));
    prompt.push_str(MANDATE);
    prompt.push_str("\n\n## Original specification\n\n");
    prompt.push_str(input.specification.trim_end());
    prompt.push_str("\n\n## Applicable project rules\n\n");
    if input.project_rules.trim().is_empty() {
        prompt.push_str("(no additional project rules configured)\n");
    } else {
        prompt.push_str(input.project_rules.trim_end());
        prompt.push('\n');
    }
    prompt.push_str("\n## Task diff against starting revision\n\n```diff\n");
    prompt.push_str(&capped(input.diff, 300_000));
    if !prompt.ends_with('\n') {
        prompt.push('\n');
    }
    prompt.push_str("```\n");
    prompt.push_str("\n## Validation status and results\n\n");
    prompt.push_str(&validation_summary(input.validation, input.has_validation));
    if !input.read_only_context.trim().is_empty() {
        prompt.push_str("\n## Read-only context\n\n");
        prompt.push_str(input.read_only_context.trim_end());
        prompt.push('\n');
    }

    match input.mode {
        ReviewMode::Discovery => {
            prompt.push_str(
                "\n## Response format (mandatory)\n\n\
Return ONLY one JSON object with this exact shape:\n\
```json\n\
{\n\
  \"verdict\": \"approve\" | \"blockers\",\n\
  \"findings\": [\n\
    {\n\
      \"basis\": \"requirement\" | \"defect\" | \"project_rule\",\n\
      \"statement\": \"concise original finding statement\",\n\
      \"requirement\": \"exact violated requirement wording or unambiguous reference\",\n\
      \"evidence\": \"specific evidence observed in the candidate\",\n\
      \"location\": \"path:line or null\",\n\
      \"consequence\": \"observable consequence of the defect\",\n\
      \"expected\": \"expected behavior\"\n\
    }\n\
  ],\n\
  \"suggestions\": [\"optional non-blocking suggestions; ignored\"]\n\
}\n\
```\n\
If there are no blocking findings, return verdict \"approve\" with \"findings\": []. \
If \"findings\" is non-empty, verdict MUST be \"blockers\".\n",
            );
        }
        ReviewMode::Verification => {
            prompt.push_str("\n## Outstanding findings (open IDs)\n\n");
            if input.open_findings.is_empty() {
                prompt.push_str("(none)\n");
            } else {
                for finding in input.open_findings {
                    prompt.push_str(&format!(
                        "- **{}** ({}): {}\n  - requirement: {}\n  - evidence: {}\n",
                        finding.finding_key,
                        finding.origin,
                        finding.statement,
                        finding.requirement,
                        finding.evidence
                    ));
                    if let Some(location) = &finding.location {
                        prompt.push_str(&format!("  - location: {location}\n"));
                    }
                    prompt.push_str(&format!(
                        "  - consequence: {}\n  - expected: {}\n",
                        finding.consequence, finding.expected
                    ));
                    if let Some(causal) = &finding.causal_evidence {
                        prompt.push_str(&format!("  - causal evidence: {causal}\n"));
                    }
                }
            }
            prompt.push_str("\n## Previous decisions (earlier rounds — do not reopen resolved items)\n\n");
            if input.previous_decisions.is_empty() {
                prompt.push_str("(none yet)\n");
            } else {
                for decision in input.previous_decisions {
                    prompt.push_str(&format!(
                        "- round {}: {} -> {} ({})\n",
                        decision.round_number,
                        decision.finding_key,
                        decision.decision,
                        decision.reason
                    ));
                }
            }
            prompt.push_str("\n## Repair summary\n\n");
            if input.repair_summary.trim().is_empty() {
                prompt.push_str("(no repair details)\n");
            } else {
                prompt.push_str(input.repair_summary.trim_end());
                prompt.push('\n');
            }
            prompt.push_str("\n## Changes since prior review\n\n```diff\n");
            if input.changes_since_prior.trim().is_empty() {
                prompt.push_str("(no changes detected since the prior reviewed candidate)\n");
            } else {
                prompt.push_str(&capped(input.changes_since_prior, 200_000));
                if !prompt.ends_with('\n') {
                    prompt.push('\n');
                }
            }
            prompt.push_str("```\n");
            prompt.push_str(
                "\n## Response format (mandatory)\n\n\
Return ONLY one JSON object with this exact shape:\n\
```json\n\
{\n\
  \"verdict\": \"approve\" | \"blockers\",\n\
  \"decisions\": [\n\
    {\n\
      \"id\": \"F1\",\n\
      \"decision\": \"resolved\" | \"unresolved\",\n\
      \"reason\": \"reasoned evidence-based decision\"\n\
    }\n\
  ],\n\
  \"regressions\": [\n\
    {\n\
      \"basis\": \"defect\" | \"requirement\" | \"project_rule\",\n\
      \"statement\": \"newly introduced critical repair regression\",\n\
      \"requirement\": \"exact violated requirement wording or concrete correctness condition\",\n\
      \"evidence\": \"specific evidence observed in the candidate\",\n\
      \"location\": \"path:line or null\",\n\
      \"consequence\": \"observable consequence\",\n\
      \"expected\": \"expected behavior\",\n\
      \"causal_evidence\": \"evidence that this regression was introduced by the repair\"\n\
    }\n\
  ],\n\
  \"suggestions\": []\n\
}\n\
```\n\
Provide exactly one reasoned decision for EVERY open finding ID listed above. \
Do NOT reopen resolved items and do NOT add new ordinary blockers or change requests; \
only a newly introduced critical repair regression with causal evidence may be recorded in \"regressions\". \
Verdict \"approve\" requires every open ID decided \"resolved\" and \"regressions\" empty; \
otherwise return verdict \"blockers\".\n",
            );
        }
    }
    prompt
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FindingRaw {
    #[serde(default)]
    basis: Option<String>,
    #[serde(default, alias = "summary", alias = "title")]
    statement: Option<String>,
    #[serde(
        default,
        alias = "criterion",
        alias = "reference",
        alias = "violated_requirement"
    )]
    requirement: Option<String>,
    #[serde(default)]
    evidence: Option<String>,
    #[serde(default, alias = "file", alias = "path")]
    location: Option<String>,
    #[serde(default, alias = "impact")]
    consequence: Option<String>,
    #[serde(default, alias = "expected_behavior")]
    expected: Option<String>,
    #[serde(default, alias = "causal")]
    causal_evidence: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscoveryRaw {
    verdict: String,
    #[serde(default)]
    findings: Option<Vec<FindingRaw>>,
    #[serde(default)]
    suggestions: Option<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionRaw {
    #[serde(alias = "finding_id", alias = "finding")]
    id: String,
    #[serde(alias = "status", alias = "result")]
    decision: String,
    #[serde(default)]
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerificationRaw {
    verdict: String,
    #[serde(default)]
    decisions: Option<Vec<DecisionRaw>>,
    #[serde(default)]
    regressions: Option<Vec<FindingRaw>>,
    #[serde(default)]
    findings: Option<Vec<Value>>,
    #[serde(default)]
    suggestions: Option<Vec<Value>>,
}

fn balanced_objects(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i;
            let mut depth = 0i32;
            let mut in_string = false;
            let mut escaped = false;
            let mut j = i;
            let mut completed = false;
            while j < bytes.len() {
                let b = bytes[j];
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_string = false;
                    }
                } else {
                    match b {
                        b'"' => in_string = true,
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                if let Ok(s) = std::str::from_utf8(&bytes[start..=j]) {
                                    out.push(s.to_string());
                                }
                                i = j;
                                completed = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                j += 1;
            }
            if !completed {
                break;
            }
        }
        i += 1;
    }
    out
}

fn is_omp_event_type(kind: &str) -> bool {
    matches!(
        kind,
        "session"
            | "message_start"
            | "message_update"
            | "message_end"
            | "tool_execution_start"
            | "tool_execution_end"
    )
}

fn extract_json_value(raw: &str) -> Option<Value> {
    // OMP JSON event stream: concatenate assistant text blocks from
    // message_end events. The raw event lines are transport wrappers, never
    // the review response itself, even when the stream has a single line.
    let mut omp_text = String::new();
    let mut saw_omp_event = false;
    for line in raw.lines() {
        if let Ok(value) = serde_json::from_str::<Value>(line) {
            let Some(kind) = value.get("type").and_then(Value::as_str) else {
                continue;
            };
            if !is_omp_event_type(kind) {
                continue;
            }
            saw_omp_event = true;
            if kind == "message_end" {
                if let Some(message) = value.get("message") {
                    if message.get("role").and_then(Value::as_str) == Some("assistant") {
                        if let Some(content) = message.get("content").and_then(Value::as_array) {
                            for block in content {
                                if block.get("type").and_then(Value::as_str) == Some("text") {
                                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                                        omp_text.push_str(text);
                                        omp_text.push('\n');
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let source = if saw_omp_event {
        omp_text.trim()
    } else {
        raw.trim()
    };
    if source.is_empty() {
        return None;
    }
    // Fenced code blocks.
    let mut fenced = Vec::new();
    let mut rest = source;
    while let Some(start) = rest.find("```") {
        rest = &rest[start + 3..];
        let body = match rest.find('\n') {
            Some(line_end) => &rest[line_end + 1..],
            None => rest,
        };
        if let Some(end) = body.find("```") {
            fenced.push(body[..end].trim().to_string());
            rest = &body[end + 3..];
        } else {
            break;
        }
    }
    // Parse complete candidate payloads first: the full response, then any
    // fenced block.
    for candidate in std::iter::once(source.to_string()).chain(fenced.iter().cloned()) {
        let trimmed = candidate.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            if value.is_object() {
                return Some(value);
            }
        }
    }
    // Embedded-object fallback for prose or partial streams.
    for candidate in fenced.iter().map(String::as_str).chain(std::iter::once(source)) {
        let trimmed = candidate.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }
        for object in balanced_objects(trimmed).into_iter().rev() {
            if let Ok(value) = serde_json::from_str::<Value>(&object) {
                if value.is_object() {
                    return Some(value);
                }
            }
        }
    }
    None
}

fn parse_verdict(raw: &str) -> std::result::Result<ReviewVerdict, String> {
    let value = raw.trim().to_ascii_lowercase();
    match value.as_str() {
        "approve" | "approved" | "pass" | "passed" | "ok" => Ok(ReviewVerdict::Approve),
        "blockers" | "blocker" | "block" | "blocked" | "changes_requested" | "request_changes"
        | "fail" => Ok(ReviewVerdict::Blockers),
        other => Err(format!(
            "unsupported verdict '{other}'; expected 'approve' or 'blockers'"
        )),
    }
}

fn required_field<'a>(
    value: Option<&'a str>,
    field: &str,
) -> std::result::Result<&'a str, String> {
    match value.map(str::trim) {
        Some(text) if !text.is_empty() => Ok(text),
        _ => Err(format!("finding is missing required non-empty field '{field}'")),
    }
}

fn parse_finding(
    raw: &FindingRaw,
    require_causal: bool,
) -> std::result::Result<FindingDetails, String> {
    let statement = raw
        .statement
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let requirement = raw
        .requirement
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let (statement, requirement) = match (statement, requirement) {
        (Some(statement), Some(requirement)) => (statement, requirement),
        (Some(statement), None) => (statement.clone(), statement),
        (None, Some(requirement)) => (requirement.clone(), requirement),
        (None, None) => {
            return Err(
                "finding is missing required 'statement' and 'requirement' wording/reference"
                    .to_string(),
            )
        }
    };
    let evidence = required_field(raw.evidence.as_deref(), "evidence")?.to_string();
    let consequence = required_field(raw.consequence.as_deref(), "consequence")?.to_string();
    let expected = required_field(raw.expected.as_deref(), "expected")?.to_string();
    let location = raw
        .location
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let basis = raw
        .basis
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|value| match value.to_ascii_lowercase().as_str() {
            "requirement" | "acceptance_criterion" | "criterion" => "requirement".to_string(),
            "defect" | "bug" | "correctness" => "defect".to_string(),
            "project_rule" | "rule" => "project_rule".to_string(),
            _ => value.to_string(),
        });
    let causal_evidence = if require_causal {
        Some(required_field(raw.causal_evidence.as_deref(), "causal_evidence")?.to_string())
    } else {
        raw.causal_evidence
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Ok(FindingDetails {
        basis,
        statement,
        requirement,
        evidence,
        location,
        consequence,
        expected,
        causal_evidence,
    })
}

pub fn parse_discovery_response(raw: &str) -> std::result::Result<ParsedDiscovery, String> {
    let value = extract_json_value(raw).ok_or_else(|| {
        "response does not contain a valid JSON object".to_string()
    })?;
    let parsed: DiscoveryRaw = serde_json::from_value(value)
        .map_err(|e| format!("response does not match discovery schema: {e}"))?;
    let verdict = parse_verdict(&parsed.verdict)?;
    let mut findings = Vec::new();
    for finding in parsed.findings.unwrap_or_default() {
        findings.push(parse_finding(&finding, false)?);
    }
    let _suggestions = parsed.suggestions;
    match (verdict, findings.is_empty()) {
        (ReviewVerdict::Approve, true) => Ok(ParsedDiscovery {
            verdict,
            findings,
        }),
        (ReviewVerdict::Blockers, false) => Ok(ParsedDiscovery {
            verdict,
            findings,
        }),
        (ReviewVerdict::Approve, false) => Err(
            "inconsistent verdict 'approve' with non-empty blocking findings; use 'blockers'"
                .to_string(),
        ),
        (ReviewVerdict::Blockers, true) => Err(
            "inconsistent verdict 'blockers' with zero findings; use 'approve'".to_string(),
        ),
    }
}

pub fn parse_verification_response(
    raw: &str,
    open_ids: &[String],
) -> std::result::Result<ParsedVerification, String> {
    let value = extract_json_value(raw).ok_or_else(|| {
        "response does not contain a valid JSON object".to_string()
    })?;
    let parsed: VerificationRaw = serde_json::from_value(value)
        .map_err(|e| format!("response does not match verification schema: {e}"))?;
    let verdict = parse_verdict(&parsed.verdict)?;
    if let Some(findings) = parsed.findings {
        if !findings.is_empty() {
            return Err(
                "verification must not add new ordinary blocking findings or change requests; only a critical repair regression with causal_evidence is allowed"
                    .to_string(),
            );
        }
    }
    let mut decisions = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for raw_decision in parsed.decisions.unwrap_or_default() {
        let id = raw_decision.id.trim().to_string();
        if id.is_empty() {
            return Err("decision is missing a finding id".to_string());
        }
        if !open_ids.iter().any(|open| open == &id) {
            let listing = if open_ids.is_empty() {
                "none".to_string()
            } else {
                open_ids.join(", ")
            };
            return Err(format!(
                "unknown verification finding id '{id}' (open ids: {listing}); resolved items cannot be reopened"
            ));
        }
        if !seen.insert(id.clone()) {
            return Err(format!("duplicate decision for finding '{id}'"));
        }
        let reason = raw_decision.reason.trim().to_string();
        if reason.is_empty() {
            return Err(format!(
                "decision for finding '{id}' must include a reason"
            ));
        }
        let resolved = match raw_decision.decision.trim().to_ascii_lowercase().as_str() {
            "resolved" | "fixed" | "addressed" => true,
            "unresolved" | "open" | "remaining" => false,
            other => {
                return Err(format!(
                    "unsupported decision '{other}' for finding '{id}'; expected 'resolved' or 'unresolved'"
                ))
            }
        };
        decisions.push(DecisionDetails {
            id,
            resolved,
            reason,
        });
    }
    for open in open_ids {
        if !seen.contains(open) {
            return Err(format!(
                "missing decision for open finding '{open}'; one reasoned decision is required per open ID"
            ));
        }
    }
    let mut regressions = Vec::new();
    for finding in parsed.regressions.unwrap_or_default() {
        regressions.push(parse_finding(&finding, true)?);
    }
    let _suggestions = parsed.suggestions;
    let all_resolved = decisions.iter().all(|d| d.resolved) && regressions.is_empty();
    match (verdict, all_resolved) {
        (ReviewVerdict::Approve, true) => Ok(ParsedVerification {
            verdict,
            decisions,
            regressions,
        }),
        (ReviewVerdict::Blockers, false) => Ok(ParsedVerification {
            verdict,
            decisions,
            regressions,
        }),
        (ReviewVerdict::Approve, false) => Err(
            "inconsistent verdict 'approve' while unresolved findings or regressions remain; use 'blockers'"
                .to_string(),
        ),
        (ReviewVerdict::Blockers, true) => Err(
            "inconsistent verdict 'blockers' although every open finding is resolved and no regression was reported; use 'approve'"
                .to_string(),
        ),
    }
}
