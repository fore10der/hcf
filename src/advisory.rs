//! Read-only Advisor inspection model shared by the CLI and MCP surfaces.
//!
//! Reports are built exclusively from persisted Advisor records (runs,
//! reviews, findings, decisions, repairs) and task attempts; they never
//! reconstruct historical verdicts from current configuration, free-form
//! logs or the current worktree.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::Value;

use crate::error::{FactoryError, Result};
use crate::storage::{
    elapsed_seconds, AdvisorDecision, AdvisorFinding, AdvisorRepair, AdvisorReview, AdvisorSummary,
    Store,
};

/// Deterministic selectors for an advisory report.
#[derive(Debug, Clone, Default)]
pub struct AdvisoryFilter {
    /// Explicit prior manual-retry run number; defaults to the latest run.
    pub run: Option<u32>,
    /// Restrict to one review round (all invocations of that round).
    pub round: Option<u32>,
    /// Restrict to one stable finding ID within the selected run.
    pub finding: Option<String>,
    /// Select remaining open blockers in the selected run.
    pub unresolved: bool,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisoryDecisionView {
    pub run_number: u32,
    pub round_number: u32,
    pub attempt_number: u32,
    pub review_id: i64,
    pub mode: String,
    pub id: String,
    pub decision: String,
    pub reason: String,
    pub created_at: String,
    pub candidate_identity: String,
    pub validation_outcome: Option<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorRepairExecution {
    pub finished_at: String,
    pub attempt_outcome: Option<String>,
    pub validation_verdict: Option<String>,
    pub error_detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorRepairView {
    pub run_number: u32,
    pub round_number: u32,
    pub finding_key: String,
    pub attempt_number: u32,
    pub instructions: String,
    pub created_at: String,
    pub execution: Option<AdvisorRepairExecution>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorFindingView {
    pub id: String,
    pub run_number: u32,
    pub origin: String,
    pub basis: Option<String>,
    /// Original stable finding statement/criterion preserved from discovery.
    pub statement: String,
    pub requirement: String,
    pub evidence: String,
    pub location: Option<String>,
    pub consequence: String,
    pub expected: String,
    pub causal_evidence: Option<String>,
    pub discovered_round: u32,
    pub discovered_attempt: u32,
    pub created_at: String,
    /// Final disposition: `open` or `resolved`.
    pub status: String,
    pub open_rounds: u32,
    /// Candidate identity at the discovery review that first recorded this
    /// finding (alias for `first_candidate_identity`).
    pub candidate_identity: Option<String>,
    pub first_candidate_identity: Option<String>,
    pub evaluations: Vec<AdvisoryDecisionView>,
    pub repairs: Vec<AdvisorRepairView>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorFindingTransition {
    pub id: String,
    /// `created`, `resolved`, or `unresolved`.
    pub action: String,
    pub statement: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisorRoundView {
    pub review_id: i64,
    pub run_number: u32,
    pub round_number: u32,
    /// 1-based invocation index for repeated attempts at the same round.
    pub invocation: u32,
    pub mode: String,
    pub attempt_number: u32,
    /// `started`, `completed`, `error`, or `interrupted`.
    pub status: String,
    /// True only for a completed review carrying a valid decision.
    pub valid: bool,
    pub verdict: Option<String>,
    pub error_kind: Option<String>,
    pub error_detail: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub duration_seconds: Option<i64>,
    pub candidate_identity: String,
    pub spec_identity: String,
    pub validation_outcome: Option<String>,
    pub findings_created: Vec<String>,
    pub decisions: Vec<AdvisoryDecisionView>,
    pub transitions: Vec<AdvisorFindingTransition>,
    /// Redacted review context (repair summary, changes since prior review…).
    pub context: Option<Value>,
    /// Redacted repair context recorded for verification rounds.
    pub repair_context: Option<Value>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AdvisoryReport {
    pub task_id: String,
    /// False only when no Advisor record exists (legacy/pre-Advisor task).
    pub recorded: bool,
    pub legacy: bool,
    pub available_runs: Vec<u32>,
    pub run: Option<AdvisorSummary>,
    pub rounds: Vec<AdvisorRoundView>,
    pub findings: Vec<AdvisorFindingView>,
    pub note: Option<String>,
}

fn validation_outcome(validation_json: Option<&str>) -> Option<String> {
    let value: Value = serde_json::from_str(validation_json?).ok()?;
    if value
        .get("skipped")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Some("SKIPPED".to_string());
    }
    value
        .get("verdict")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn valid_review(review: &AdvisorReview) -> bool {
    review.status == "completed"
        && matches!(review.verdict.as_deref(), Some("approve") | Some("blockers"))
}

fn decision_view(
    decision: &AdvisorDecision,
    reviews: &[AdvisorReview],
    run_number: u32,
) -> AdvisoryDecisionView {
    let review = reviews
        .iter()
        .rev()
        .find(|review| review.round_number == decision.round_number && review.status == "completed");
    AdvisoryDecisionView {
        run_number,
        round_number: decision.round_number,
        attempt_number: review.map(|r| r.attempt_number).unwrap_or(0),
        review_id: review.map(|r| r.id).unwrap_or(0),
        mode: review.map(|r| r.mode.clone()).unwrap_or_default(),
        id: decision.finding_key.clone(),
        decision: decision.decision.clone(),
        reason: decision.reason.clone(),
        created_at: decision.created_at.clone(),
        candidate_identity: review
            .map(|r| r.candidate_identity.clone())
            .unwrap_or_default(),
        validation_outcome: review.and_then(|r| validation_outcome(r.validation_json.as_deref())),
    }
}

fn repair_view(
    repair: &AdvisorRepair,
    run_number: u32,
) -> AdvisorRepairView {
    let execution = repair.finished_at.as_ref().map(|finished| AdvisorRepairExecution {
        finished_at: finished.clone(),
        attempt_outcome: repair.attempt_outcome.clone(),
        validation_verdict: repair.validation_verdict.clone(),
        error_detail: repair.error_detail.clone(),
    });
    AdvisorRepairView {
        run_number,
        round_number: repair.round_number,
        finding_key: repair.finding_key.clone(),
        attempt_number: repair.attempt_number,
        instructions: repair.instructions.clone(),
        created_at: repair.created_at.clone(),
        execution,
    }
}

fn round_view(
    review: &AdvisorReview,
    run_number: u32,
    invocation: u32,
    findings: &[AdvisorFinding],
    decisions: &[AdvisorDecision],
    reviews: &[AdvisorReview],
) -> AdvisorRoundView {
    let completed = review.status == "completed";
    let created: Vec<String> = if completed {
        findings
            .iter()
            .filter(|finding| finding.discovered_round == review.round_number)
            .map(|finding| finding.finding_key.clone())
            .collect()
    } else {
        Vec::new()
    };
    let round_decisions: Vec<AdvisorDecision> = if completed {
        let mut list: Vec<AdvisorDecision> = decisions
            .iter()
            .filter(|decision| decision.round_number == review.round_number)
            .cloned()
            .collect();
        list.sort_by_key(|decision| decision.id);
        list
    } else {
        Vec::new()
    };
    let decision_views: Vec<AdvisoryDecisionView> = round_decisions
        .iter()
        .map(|decision| {
            let mut view = decision_view(decision, reviews, run_number);
            view.review_id = review.id;
            view.attempt_number = review.attempt_number;
            view.mode = review.mode.clone();
            view.candidate_identity = review.candidate_identity.clone();
            view.validation_outcome = validation_outcome(review.validation_json.as_deref());
            view
        })
        .collect();
    let mut transitions = Vec::new();
    if completed {
        for key in &created {
            let statement = findings
                .iter()
                .find(|finding| &finding.finding_key == key)
                .map(|finding| finding.statement.clone());
            transitions.push(AdvisorFindingTransition {
                id: key.clone(),
                action: "created".to_string(),
                statement,
                reason: None,
            });
        }
        for decision in &decision_views {
            transitions.push(AdvisorFindingTransition {
                id: decision.id.clone(),
                action: decision.decision.clone(),
                statement: None,
                reason: Some(decision.reason.clone()),
            });
        }
    }
    AdvisorRoundView {
        review_id: review.id,
        run_number,
        round_number: review.round_number,
        invocation,
        mode: review.mode.clone(),
        attempt_number: review.attempt_number,
        status: review.status.clone(),
        valid: valid_review(review),
        verdict: review.verdict.clone(),
        error_kind: review.error_kind.clone(),
        error_detail: review.error_detail.clone(),
        started_at: review.started_at.clone(),
        finished_at: review.finished_at.clone(),
        duration_seconds: elapsed_seconds(&review.started_at, review.finished_at.as_deref()),
        candidate_identity: review.candidate_identity.clone(),
        spec_identity: review.spec_identity.clone(),
        validation_outcome: validation_outcome(review.validation_json.as_deref()),
        findings_created: created,
        decisions: decision_views,
        transitions,
        context: review
            .context_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<Value>(json).ok()),
        repair_context: review
            .repair_context_json
            .as_deref()
            .and_then(|json| serde_json::from_str::<Value>(json).ok()),
    }
}

/// Build one deterministic advisory report for a task. Missing explicit
/// selectors are errors and are never reported as approval.
pub async fn build_report(
    store: &Store,
    task_id: &str,
    filter: &AdvisoryFilter,
) -> Result<AdvisoryReport> {
    let runs = store.advisor_runs(task_id).await?;
    let available_runs: Vec<u32> = runs.iter().map(|run| run.run_number).collect();
    if runs.is_empty() {
        return Ok(AdvisoryReport {
            task_id: task_id.to_string(),
            recorded: false,
            legacy: true,
            available_runs,
            run: None,
            rounds: Vec::new(),
            findings: Vec::new(),
            note: Some(
                "no Advisor review records for this task (legacy or pre-Advisor task); this is not an approval"
                    .to_string(),
            ),
        });
    }
    let selected_number = filter
        .run
        .unwrap_or_else(|| runs.last().map(|run| run.run_number).unwrap_or(1));
    let Some(run) = runs
        .iter()
        .find(|run| run.run_number == selected_number)
        .cloned()
    else {
        return Err(FactoryError::user(format!(
            "no Advisor run {selected_number} recorded for {task_id}; available runs: {}; this is not an approval",
            available_runs
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    };
    let summaries = store.advisor_summaries(task_id).await?;
    let summary = summaries
        .into_iter()
        .find(|summary| summary.run_number == selected_number);
    let reviews = store.advisor_reviews(run.id).await?;
    let findings = store.advisor_findings(run.id).await?;
    let decisions = store.advisor_decisions(run.id).await?;
    let repairs = store.advisor_repairs(run.id).await?;
    let completed_rounds = reviews
        .iter()
        .filter(|review| review.status == "completed")
        .count() as u32;

    if let Some(round) = filter.round {
        if !reviews.iter().any(|review| review.round_number == round) {
            let recorded: Vec<String> = {
                let mut rounds: Vec<u32> =
                    reviews.iter().map(|review| review.round_number).collect();
                rounds.sort_unstable();
                rounds.dedup();
                rounds.into_iter().map(|r| r.to_string()).collect()
            };
            return Err(FactoryError::user(format!(
                "no review round {round} recorded in Advisor run {selected_number} for {task_id}; recorded round numbers: {}; this is not an approval",
                if recorded.is_empty() {
                    "none".to_string()
                } else {
                    recorded.join(", ")
                }
            )));
        }
    }
    if let Some(key) = filter.finding.as_deref() {
        if !findings.iter().any(|finding| finding.finding_key == key) {
            return Err(FactoryError::user(format!(
                "no finding '{key}' recorded in Advisor run {selected_number} for {task_id}; available runs: {} (select a prior run with --run); this is not an approval",
                available_runs
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }

    let mut invocation_counts: BTreeMap<u32, u32> = BTreeMap::new();
    // Track original finding order for transition rendering.
    let mut findings_sorted = findings.clone();
    findings_sorted.sort_by_key(|finding| finding.id);
    let mut all_rounds = Vec::with_capacity(reviews.len());
    let mut reviews_sorted = reviews.clone();
    reviews_sorted.sort_by_key(|review| review.id);
    for review in &reviews_sorted {
        let invocation = invocation_counts
            .entry(review.round_number)
            .or_insert(0);
        *invocation += 1;
        let invocation = *invocation;
        all_rounds.push(round_view(
            review,
            run.run_number,
            invocation,
            &findings_sorted,
            &decisions,
            &reviews_sorted,
        ));
    }

    let mut finding_views = Vec::with_capacity(findings_sorted.len());
    for finding in &findings_sorted {
        let mut evaluations: Vec<AdvisoryDecisionView> = decisions
            .iter()
            .filter(|decision| decision.finding_key == finding.finding_key)
            .map(|decision| decision_view(decision, &reviews_sorted, run.run_number))
            .collect();
        evaluations.sort_by_key(|view| (view.round_number, view.review_id));
        let finding_repairs: Vec<AdvisorRepairView> = repairs
            .iter()
            .filter(|repair| repair.finding_key == finding.finding_key)
            .map(|repair| repair_view(repair, run.run_number))
            .collect();
        let first_candidate_identity = reviews_sorted
            .iter()
            .find(|review| {
                review.status == "completed" && review.round_number == finding.discovered_round
            })
            .map(|review| review.candidate_identity.clone());
        let last_round = if finding.status == "resolved" {
            evaluations
                .iter()
                .rev()
                .find(|evaluation| evaluation.decision == "resolved")
                .map(|evaluation| evaluation.round_number)
                .unwrap_or(finding.discovered_round)
        } else {
            completed_rounds.max(finding.discovered_round)
        };
        let open_rounds = last_round.saturating_sub(finding.discovered_round) + 1;
        finding_views.push(AdvisorFindingView {
            id: finding.finding_key.clone(),
            run_number: run.run_number,
            origin: finding.origin.clone(),
            basis: finding.basis.clone(),
            statement: finding.statement.clone(),
            requirement: finding.requirement.clone(),
            evidence: finding.evidence.clone(),
            location: finding.location.clone(),
            consequence: finding.consequence.clone(),
            expected: finding.expected.clone(),
            causal_evidence: finding.causal_evidence.clone(),
            discovered_round: finding.discovered_round,
            discovered_attempt: finding.discovered_attempt,
            created_at: finding.created_at.clone(),
            status: finding.status.clone(),
            open_rounds,
            candidate_identity: first_candidate_identity.clone(),
            first_candidate_identity,
            evaluations,
            repairs: finding_repairs,
        });
    }

    let mut selected_findings = finding_views;
    if let Some(key) = filter.finding.as_deref() {
        selected_findings.retain(|finding| finding.id == key);
    }
    if filter.unresolved {
        selected_findings.retain(|finding| finding.status == "open");
    }
    if let Some(round) = filter.round {
        selected_findings.retain(|finding| {
            finding.discovered_round == round
                || finding
                    .evaluations
                    .iter()
                    .any(|evaluation| evaluation.round_number == round)
        });
    }
    if filter.finding.is_some() && selected_findings.is_empty() {
        return Err(FactoryError::user(format!(
            "finding '{}' has no recorded history in the selected filter for Advisor run {selected_number} of {task_id}; this is not an approval",
            filter.finding.as_deref().unwrap_or("")
        )));
    }

    let touched_rounds: BTreeSet<u32> = selected_findings
        .iter()
        .flat_map(|finding| {
            std::iter::once(finding.discovered_round).chain(
                finding
                    .evaluations
                    .iter()
                    .map(|evaluation| evaluation.round_number),
            )
        })
        .collect();
    let mut selected_rounds = all_rounds;
    if let Some(round) = filter.round {
        selected_rounds.retain(|view| view.round_number == round);
    } else if (filter.finding.is_some() || filter.unresolved) && !selected_findings.is_empty() {
        selected_rounds.retain(|view| touched_rounds.contains(&view.round_number));
    }

    let note = if run.status == "SKIPPED" {
        Some(format!(
            "Advisor review was skipped for run {selected_number} (0 rounds executed; not an approval)"
        ))
    } else if filter.unresolved && selected_findings.is_empty() {
        Some(format!(
            "no unresolved blockers remain in Advisor run {selected_number} (status: {})",
            summary
                .as_ref()
                .map(|summary| summary.status.as_str())
                .unwrap_or(&run.status)
        ))
    } else {
        None
    };

    Ok(AdvisoryReport {
        task_id: task_id.to_string(),
        recorded: true,
        legacy: false,
        available_runs,
        run: summary,
        rounds: selected_rounds,
        findings: selected_findings,
        note,
    })
}
