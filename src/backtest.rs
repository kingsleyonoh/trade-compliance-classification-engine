use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    classification::outcome::outcome_decision,
    rules::wasm_runtime::{RuleRuntime, RuleRuntimeError, RuntimeClassification},
};

mod fixtures;

pub use fixtures::{release_labeled_cases, release_rule_pack};

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct LabeledBacktestCase {
    pub sku: String,
    pub product: Value,
    pub expected_code: Option<String>,
    #[serde(default)]
    pub denied_goods: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct BacktestCaseResult {
    pub sku: String,
    pub expected_code: Option<String>,
    pub predicted_code: Option<String>,
    pub matched: bool,
    pub confidence: f64,
    pub risk_band: String,
    pub status: String,
    pub required_review: bool,
    pub denied_goods: bool,
    pub matched_rule_ids: Vec<String>,
    pub rejected_candidate_count: usize,
    pub failure_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ConfusionEntry {
    pub expected_code: String,
    pub predicted_code: String,
    pub count: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct BacktestReport {
    pub total: usize,
    pub exact_matches: usize,
    pub mismatches: usize,
    pub exact_code_accuracy: f64,
    pub review_count: usize,
    pub review_rate: f64,
    pub false_low_risk_denied: usize,
    pub explained_cases: usize,
    pub explainability_coverage: f64,
    pub confusion_matrix: Vec<ConfusionEntry>,
    pub case_results: Vec<BacktestCaseResult>,
    pub passed: bool,
}

pub fn evaluate_release_backtest() -> Result<BacktestReport, RuleRuntimeError> {
    evaluate_backtest(&release_rule_pack(), &release_labeled_cases())
}

pub fn evaluate_backtest(
    rule_pack: &Value,
    cases: &[LabeledBacktestCase],
) -> Result<BacktestReport, RuleRuntimeError> {
    let runtime = RuleRuntime::deterministic_test_runtime(10_000, Duration::from_millis(100));
    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        let outcome = runtime.evaluate_json(rule_pack, &case.product)?;
        results.push(build_case_result(case, outcome));
    }
    Ok(summarize_results(results))
}

pub fn summarize_results(case_results: Vec<BacktestCaseResult>) -> BacktestReport {
    let total = case_results.len();
    let exact_matches = case_results.iter().filter(|case| case.matched).count();
    let mismatches = total.saturating_sub(exact_matches);
    let review_count = case_results
        .iter()
        .filter(|case| case.required_review)
        .count();
    let false_low_risk_denied = case_results
        .iter()
        .filter(|case| case.denied_goods && case.risk_band == "low")
        .count();
    let explained_cases = case_results
        .iter()
        .filter(|case| is_explained(case))
        .count();
    let exact_code_accuracy = ratio(exact_matches, total);
    let review_rate = ratio(review_count, total);
    let explainability_coverage = ratio(explained_cases, total);
    let confusion_matrix = build_confusion_matrix(&case_results);
    let passed = total > 0
        && exact_code_accuracy >= 0.85
        && review_rate <= 0.20
        && false_low_risk_denied == 0;
    BacktestReport {
        total,
        exact_matches,
        mismatches,
        exact_code_accuracy,
        review_count,
        review_rate,
        false_low_risk_denied,
        explained_cases,
        explainability_coverage,
        confusion_matrix,
        case_results,
        passed,
    }
}

fn build_case_result(
    case: &LabeledBacktestCase,
    outcome: RuntimeClassification,
) -> BacktestCaseResult {
    let decision = outcome_decision(&outcome);
    let matched = outcome.selected_code == case.expected_code;
    let matched_rule_ids = outcome
        .matched_rules
        .iter()
        .filter_map(|rule| rule.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    BacktestCaseResult {
        sku: case.sku.clone(),
        expected_code: case.expected_code.clone(),
        predicted_code: outcome.selected_code,
        matched,
        confidence: outcome.confidence,
        risk_band: outcome.risk_band,
        status: decision.status.to_owned(),
        required_review: decision.status == "needs_review",
        denied_goods: case.denied_goods,
        matched_rule_ids,
        rejected_candidate_count: outcome.rejected_candidates.len(),
        failure_reason: decision.failure_reason.map(str::to_owned),
    }
}

fn build_confusion_matrix(results: &[BacktestCaseResult]) -> Vec<ConfusionEntry> {
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for case in results {
        let expected = case
            .expected_code
            .clone()
            .unwrap_or_else(|| "<none>".to_owned());
        let predicted = case
            .predicted_code
            .clone()
            .unwrap_or_else(|| "<none>".to_owned());
        *counts.entry((expected, predicted)).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .map(|((expected_code, predicted_code), count)| ConfusionEntry {
            expected_code,
            predicted_code,
            count,
        })
        .collect()
}

fn is_explained(case: &BacktestCaseResult) -> bool {
    !case.matched_rule_ids.is_empty()
        || case.rejected_candidate_count > 0
        || case.failure_reason.is_some()
}

fn ratio(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        numerator as f64 / denominator as f64
    }
}
