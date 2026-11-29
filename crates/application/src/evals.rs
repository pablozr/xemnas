//! Offline evals for the extraction (E1) and the automatic judge (E2).
//!
//! Pure functions and the labels the gates read; no IO here. The gold set
//! lives on the user's disk (`%LOCALAPPDATA%\xemnas\evals\e1\`) and the live
//! rounds are recorded by model and prompt version, so the gates can run
//! without calling the provider (`adr-0020-evals-extracao-e-juiz.md`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::auto_approval::{similarity, Verdict, DUPLICATE_AT};

/// Version of the prompts a round used: the first eight hex digits of the
/// sha256 over `name\0text\0`, in the order the ADR fixes.
pub fn prompt_version(prompts: &[(&str, &str)]) -> String {
    let mut hasher = Sha256::new();
    for (name, text) in prompts {
        hasher.update(name.as_bytes());
        hasher.update([0]);
        hasher.update(text.as_bytes());
        hasher.update([0]);
    }
    hasher
        .finalize()
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Wilson 95% interval of `k` of `n`.
pub fn wilson(k: usize, n: usize) -> (f64, f64) {
    if n == 0 {
        return (0.0, 0.0);
    }
    let n = n as f64;
    let p = k as f64 / n;
    let z = 1.959_963_984_540_054_f64;
    let denominator = 1.0 + z * z / n;
    let centre = (p + z * z / (2.0 * n)) / denominator;
    let half = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt() / denominator;
    ((centre - half).max(0.0), (centre + half).min(1.0))
}

/// Lowercase, without punctuation or backticks, with single spaces.
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.trim().to_string()
}

/// Overlap of two texts, on the same word similarity the duplicate rule uses.
pub fn overlap(a: &str, b: &str) -> f64 {
    similarity(a, b)
}

/// A rate with its denominator, so every report can print the Wilson interval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rate {
    /// How many were counted.
    pub yes: usize,
    /// How many were eligible.
    pub total: usize,
}

impl Rate {
    /// A rate of `yes` out of `total`.
    pub fn new(yes: usize, total: usize) -> Self {
        Self { yes, total }
    }

    /// The point estimate, 0 when there is nothing to measure.
    pub fn value(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            self.yes as f64 / self.total as f64
        }
    }

    /// The 95% Wilson interval.
    pub fn interval(&self) -> (f64, f64) {
        wilson(self.yes, self.total)
    }

    /// `0.87 [0.80–0.92] (131/150)`, the format the reports use.
    pub fn display(&self) -> String {
        if self.total == 0 {
            return "n/a (0/0)".to_string();
        }
        let (low, high) = self.interval();
        format!(
            "{:.2} [{:.2}–{:.2}] ({}/{})",
            self.value(),
            low,
            high,
            self.yes,
            self.total
        )
    }
}

/// Whether a label says the item is right.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Answer {
    /// Faithful.
    Yes,
    /// Partly faithful.
    Partial,
    /// Wrong.
    No,
}

/// Whether the item is in force.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    /// The norm in force.
    #[serde(rename = "vigente")]
    InForce,
    /// Suggested, not approved.
    #[serde(rename = "proposta")]
    Proposed,
    /// Replaced by a newer decision.
    #[serde(rename = "superada")]
    Superseded,
    /// A motive, not a norm.
    #[serde(rename = "justificativa")]
    Rationale,
}

/// Who filled the label.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Labeler {
    /// The user, the gold standard.
    #[default]
    #[serde(rename = "user")]
    User,
    /// The PM's preliminary audit, never gold.
    #[serde(rename = "pm")]
    Pm,
    /// Imported from the audit column.
    #[serde(rename = "auditoria")]
    Audit,
}

/// One labelled item of the gold set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Label {
    /// Stable id of the item in the run.
    pub item_id: String,
    /// Capture the item came from.
    pub capture_id: String,
    /// Candidate decision or claim.
    pub kind: String,
    /// The item's text, kept to inherit labels to a new round.
    pub text: String,
    /// `S`, `P` or `N` in the ficha.
    pub correct: Answer,
    /// Whether a coding agent gains something it would not read elsewhere.
    pub useful: bool,
    /// `no`, `parent` or `other:<ref>`.
    pub duplicate: String,
    /// Whether the item is in force.
    pub state: State,
    /// Filled only when the user disagrees with the derived rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_override: Option<Verdict>,
    /// Free note.
    #[serde(default)]
    pub note: String,
    /// Who wrote it.
    #[serde(default)]
    pub labeler: Labeler,
}

impl Label {
    /// Whether the item repeats another one.
    pub fn duplicated(&self) -> bool {
        self.duplicate != "no"
    }

    /// Whether the item is in force.
    pub fn in_force(&self) -> bool {
        self.state == State::InForce
    }
}

/// The verdict the fixed rule derives from a label.
pub fn expected_verdict(label: &Label) -> Verdict {
    if let Some(verdict) = label.judge_override {
        return verdict;
    }
    if label.correct == Answer::No || !label.useful || label.duplicated() {
        return Verdict::Discarded;
    }
    if label.correct == Answer::Yes && label.in_force() {
        return Verdict::Accepted;
    }
    Verdict::NeedsHuman
}

/// An item produced by a run, for the recall count.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProducedItem {
    /// Capture the item came from.
    pub capture_id: String,
    /// The item's text.
    pub text: String,
}

/// A decision that should have been extracted, written by the user.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExpectedItem {
    /// Capture the decision belongs to.
    pub capture_id: String,
    /// `question → choice`.
    pub text: String,
}

/// The extraction metrics of the ADR, each with its denominator.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExtractionMetrics {
    /// Items faithful to the source.
    pub precision: Rate,
    /// Items an agent gains from.
    pub useful: Rate,
    /// Items that repeat another.
    pub duplicate: Rate,
    /// Items with a state other than in force.
    pub wrong_state: Rate,
    /// Decisions that should have come out and did.
    pub recall: Rate,
    /// Accepted items that are right and useful (the MVP criterion).
    pub accepted_correct_useful: Rate,
    /// Accepted items that repeat another.
    pub accepted_duplicate: Rate,
}

/// Computes the extraction metrics of `labels`, with `produced` from the run
/// and `expected` from the recall rows. `verdicts` is the run's judge verdict
/// per item, when the run has one.
pub fn extraction_metrics(
    labels: &[Label],
    produced: &[ProducedItem],
    expected: &[ExpectedItem],
    verdicts: &BTreeMap<String, Verdict>,
) -> ExtractionMetrics {
    let mut precision = Rate::new(0, labels.len());
    let mut useful = Rate::new(0, labels.len());
    let mut duplicate = Rate::new(0, labels.len());
    let mut wrong_state = Rate::new(0, labels.len());
    let mut accepted_correct_useful = Rate::default();
    let mut accepted_duplicate = Rate::default();
    for label in labels {
        if label.correct == Answer::Yes {
            precision.yes += 1;
        }
        if label.useful {
            useful.yes += 1;
        }
        if label.duplicated() {
            duplicate.yes += 1;
        }
        if !label.in_force() {
            wrong_state.yes += 1;
        }
        if verdicts.get(&label.item_id) == Some(&Verdict::Accepted) {
            accepted_correct_useful.total += 1;
            accepted_duplicate.total += 1;
            if label.correct == Answer::Yes && label.useful {
                accepted_correct_useful.yes += 1;
            }
            if label.duplicated() {
                accepted_duplicate.yes += 1;
            }
        }
    }
    let mut recall = Rate::new(0, expected.len());
    for want in expected {
        let found = produced.iter().any(|item| {
            item.capture_id == want.capture_id && overlap(&item.text, &want.text) >= DUPLICATE_AT
        });
        if found {
            recall.yes += 1;
        }
    }
    ExtractionMetrics {
        precision,
        useful,
        duplicate,
        wrong_state,
        recall,
        accepted_correct_useful,
        accepted_duplicate,
    }
}

/// The 3×3 agreement of the judge with the labels, in the order accept,
/// discard, human.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JudgeMetrics {
    /// Of the accepted items, the share the labels would accept.
    pub accept_precision: Rate,
    /// Of the items the labels would not accept, the share the judge barred.
    pub bar_rate: Rate,
    /// Share of items the judge sent to the person.
    pub human_rate: Rate,
    /// Cohen's kappa of the two verdicts.
    pub kappa: f64,
    /// Rows are the expected verdict, columns the judge's.
    pub matrix: [[usize; 3]; 3],
}

fn verdict_index(verdict: Verdict) -> usize {
    match verdict {
        Verdict::Accepted => 0,
        Verdict::Discarded => 1,
        Verdict::NeedsHuman => 2,
    }
}

/// Computes the judge metrics over the labels that have a verdict.
pub fn judge_metrics(labels: &[Label], verdicts: &BTreeMap<String, Verdict>) -> JudgeMetrics {
    let mut metrics = JudgeMetrics::default();
    let mut human = Rate::default();
    for label in labels {
        let Some(actual) = verdicts.get(&label.item_id) else {
            continue;
        };
        let expected = expected_verdict(label);
        metrics.matrix[verdict_index(expected)][verdict_index(*actual)] += 1;
        if *actual == Verdict::Accepted {
            metrics.accept_precision.total += 1;
            if expected == Verdict::Accepted {
                metrics.accept_precision.yes += 1;
            }
        }
        if expected != Verdict::Accepted {
            metrics.bar_rate.total += 1;
            if *actual != Verdict::Accepted {
                metrics.bar_rate.yes += 1;
            }
        }
        human.total += 1;
        if *actual == Verdict::NeedsHuman {
            human.yes += 1;
        }
    }
    metrics.human_rate = human;
    metrics.kappa = kappa(&metrics.matrix);
    metrics
}

/// Cohen's kappa of a square matrix.
fn kappa(matrix: &[[usize; 3]; 3]) -> f64 {
    let total: usize = matrix.iter().flatten().sum();
    if total == 0 {
        return 0.0;
    }
    let total = total as f64;
    let diagonal: usize = (0..3).map(|at| matrix[at][at]).sum();
    let agree = diagonal as f64 / total;
    let expected: f64 = (0..3)
        .map(|at| {
            let row: usize = matrix[at].iter().sum();
            let column: usize = (0..3).map(|other| matrix[other][at]).sum();
            row as f64 * column as f64
        })
        .sum::<f64>()
        / (total * total);
    if (1.0 - expected).abs() < f64::EPSILON {
        // One class only: perfect agreement is 1, no agreement is 0.
        if agree >= 1.0 {
            1.0
        } else {
            0.0
        }
    } else {
        (agree - expected) / (1.0 - expected)
    }
}

/// An item of a new round, waiting for a label.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EvalItem {
    /// Capture the item came from.
    pub capture_id: String,
    /// Candidate decision or claim.
    pub kind: String,
    /// The item's text.
    pub text: String,
}

/// What `inherit` found for a new item.
#[derive(Clone, Debug, PartialEq)]
pub enum Inheritance {
    /// One labelled item of the same capture matches.
    Label(Label),
    /// Nothing matches: the item needs a label.
    Missing,
    /// More than one match: the item goes to the short delta sheet.
    Ambiguous,
}

/// Labels a new item from an equal one of the same capture and kind.
pub fn inherit(item: &EvalItem, labelled: &[Label]) -> Inheritance {
    let mut matches: Vec<Label> = labelled
        .iter()
        .filter(|label| label.capture_id == item.capture_id && label.kind == item.kind)
        .filter(|label| {
            normalize(&label.text) == normalize(&item.text)
                || overlap(&label.text, &item.text) >= DUPLICATE_AT
        })
        .cloned()
        .collect();
    match matches.len() {
        0 => Inheritance::Missing,
        1 => Inheritance::Label(matches.remove(0)),
        _ => Inheritance::Ambiguous,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(correct: Answer, useful: bool, duplicate: &str, state: State) -> Label {
        Label {
            item_id: "i1".into(),
            capture_id: "c1".into(),
            kind: "candidate".into(),
            text: "texto".into(),
            correct,
            useful,
            duplicate: duplicate.into(),
            state,
            judge_override: None,
            note: String::new(),
            labeler: Labeler::User,
        }
    }

    #[test]
    fn the_prompt_version_is_stable_and_ordered() {
        let one = prompt_version(&[("a", "x"), ("b", "y")]);
        assert_eq!(one.len(), 8);
        assert_eq!(one, prompt_version(&[("a", "x"), ("b", "y")]));
        assert_ne!(one, prompt_version(&[("b", "y"), ("a", "x")]));
        assert_ne!(one, prompt_version(&[("a", "x")]));
    }

    #[test]
    fn the_wilson_interval_brackets_the_rate() {
        let (low, high) = wilson(5, 10);
        assert!(low < 0.5 && high > 0.5);
        assert!(low >= 0.0 && high <= 1.0);
        assert_eq!(wilson(0, 0), (0.0, 0.0));
        assert_eq!(wilson(0, 10).0, 0.0);
        assert!(wilson(10, 10).1 > 0.6 && wilson(10, 10).1 < 1.0);
    }

    #[test]
    fn normalize_drops_punctuation_and_collapses_spaces() {
        assert_eq!(
            normalize("  Onde `guardar` a CHAVE?  "),
            "onde guardar a chave"
        );
    }

    #[test]
    fn the_expected_verdict_follows_the_fixed_rule() {
        assert_eq!(
            expected_verdict(&label(Answer::Yes, true, "no", State::InForce)),
            Verdict::Accepted
        );
        assert_eq!(
            expected_verdict(&label(Answer::No, true, "no", State::InForce)),
            Verdict::Discarded
        );
        assert_eq!(
            expected_verdict(&label(Answer::Yes, false, "no", State::InForce)),
            Verdict::Discarded
        );
        assert_eq!(
            expected_verdict(&label(Answer::Yes, true, "parent", State::InForce)),
            Verdict::Discarded
        );
        assert_eq!(
            expected_verdict(&label(Answer::Partial, true, "no", State::InForce)),
            Verdict::NeedsHuman
        );
        let mut overridden = label(Answer::Yes, true, "no", State::InForce);
        overridden.judge_override = Some(Verdict::NeedsHuman);
        assert_eq!(expected_verdict(&overridden), Verdict::NeedsHuman);
    }

    #[test]
    fn the_metrics_count_with_their_denominators() {
        let mut labels = vec![
            label(Answer::Yes, true, "no", State::InForce),
            label(Answer::No, true, "no", State::InForce),
            label(Answer::Yes, true, "parent", State::InForce),
            label(Answer::Partial, true, "no", State::Proposed),
        ];
        for (at, label) in labels.iter_mut().enumerate() {
            label.item_id = format!("i{at}");
        }
        let mut verdicts = BTreeMap::new();
        verdicts.insert("i0".to_string(), Verdict::Accepted);
        let metrics = extraction_metrics(&labels, &[], &[], &verdicts);
        assert_eq!(metrics.precision, Rate::new(2, 4));
        assert_eq!(metrics.duplicate, Rate::new(1, 4));
        assert_eq!(metrics.wrong_state, Rate::new(1, 4));
        assert_eq!(metrics.accepted_correct_useful, Rate::new(1, 1));
    }

    #[test]
    fn recall_matches_produced_items_by_overlap() {
        let expected = vec![ExpectedItem {
            capture_id: "c1".into(),
            text: "Onde guardar a chave? → no cofre".into(),
        }];
        let produced = vec![ProducedItem {
            capture_id: "c1".into(),
            text: "onde guardar a chave no cofre".into(),
        }];
        let metrics = extraction_metrics(&[], &produced, &expected, &BTreeMap::new());
        assert_eq!(metrics.recall, Rate::new(1, 1));
    }

    #[test]
    fn the_judge_matrix_and_kappa_read_the_verdicts() {
        let mut labels = Vec::new();
        let mut verdicts = BTreeMap::new();
        for at in 0..4 {
            let mut item = label(Answer::Yes, true, "no", State::InForce);
            item.item_id = format!("i{at}");
            labels.push(item);
            verdicts.insert(format!("i{at}"), Verdict::Accepted);
        }
        let metrics = judge_metrics(&labels, &verdicts);
        assert_eq!(metrics.matrix[0][0], 4);
        assert_eq!(metrics.accept_precision, Rate::new(4, 4));
        assert!((metrics.kappa - 1.0).abs() < 1e-9);
        assert_eq!(metrics.human_rate, Rate::new(0, 4));
    }

    #[test]
    fn inherit_finds_equal_items_and_flags_ambiguity() {
        let labelled = vec![label(Answer::Yes, true, "no", State::InForce)];
        let item = EvalItem {
            capture_id: "c1".into(),
            kind: "candidate".into(),
            text: "Texto".into(),
        };
        assert!(matches!(inherit(&item, &labelled), Inheritance::Label(_)));
        let other_capture = EvalItem {
            capture_id: "c2".into(),
            ..item.clone()
        };
        assert_eq!(inherit(&other_capture, &labelled), Inheritance::Missing);
        let mut second = labelled[0].clone();
        second.item_id = "i2".into();
        let twice = vec![labelled[0].clone(), second];
        assert_eq!(inherit(&item, &twice), Inheritance::Ambiguous);
    }
}
