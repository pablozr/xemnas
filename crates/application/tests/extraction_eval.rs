//! Offline gates of the extraction (E1) and the judge (E2).
//!
//! They read the gold set on the user's disk (`XEMNAS_EVALS_DIR`, with
//! `XEMNAS_EVAL_DIR` as its older name, or `%LOCALAPPDATA%\xemnas\evals\e1`),
//! never the provider. Without the gold set
//! they print a skip line and pass, which is the CI case.
//!
//! Run with `cargo test --locked -p application --test extraction_eval
//! -- --ignored --nocapture`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use application::auto_approval::Verdict;
use application::evals::{
    extraction_metrics, judge_metrics, ExpectedItem, Label, ProducedItem, Rate,
};

#[derive(Clone, serde::Deserialize)]
struct ItemRow {
    item_id: String,
    capture_id: String,
    text: String,
    #[serde(default)]
    verdict: Option<String>,
    #[serde(default)]
    era: String,
}

fn gold_dir() -> PathBuf {
    if let Some(dir) =
        std::env::var_os("XEMNAS_EVALS_DIR").or_else(|| std::env::var_os("XEMNAS_EVAL_DIR"))
    {
        return PathBuf::from(dir);
    }
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default())
        .join("xemnas")
        .join("evals")
        .join("e1")
}

fn lines(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
}

fn labels(dir: &Path) -> Vec<Label> {
    lines(&dir.join("labels.jsonl"))
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn expected(dir: &Path) -> Vec<ExpectedItem> {
    lines(&dir.join("expected.jsonl"))
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn items(dir: &Path) -> Vec<ItemRow> {
    lines(&dir.join("runs").join("prod").join("items.jsonl"))
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn verdicts(items: &[ItemRow]) -> BTreeMap<String, Verdict> {
    items
        .iter()
        .filter_map(|item| {
            item.verdict
                .as_deref()
                .and_then(Verdict::parse)
                .map(|verdict| (item.item_id.clone(), verdict))
        })
        .collect()
}

/// The model the profile asks for.
fn profile_model() -> Option<String> {
    let path = application::paths::AppPaths::from_env().ai_profile;
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get("model")?.as_str().map(str::to_owned)
}

/// The four prompts a round is versioned by, in the ADR order.
fn prompt_version() -> String {
    application::evals::prompt_version(&[
        ("TRIAGE_PROMPT", application::extract::TRIAGE_PROMPT),
        ("SYSTEM_PROMPT", application::extract::SYSTEM_PROMPT),
        ("CLAIM_PROMPT", application::claim_suggestions::CLAIM_PROMPT),
        ("REVIEW_PROMPT", application::auto_approval::REVIEW_PROMPT),
    ])
}

/// Every round is recorded under the profile's model and the current prompt
/// version; a changed model or prompt needs a new live round, as the ADR fixes.
fn check_round(dir: &Path, gate: &str) {
    let Some(model) = profile_model() else {
        println!("skip {gate}: no ai-profile.json to read the model");
        return;
    };
    let version = prompt_version();
    if !dir.join("runs").join(&model).join(&version).is_dir() {
        panic!("stale: needs live round ({model}, {version})");
    }
    println!("{gate}: live round {model}/{version}");
}

/// Labels and items of a run, failing when the coverage is under 90%.
fn covered(dir: &Path, run: &[ItemRow]) -> Vec<Label> {
    let labelled = labels(dir);
    let known: BTreeMap<&str, &Label> = labelled
        .iter()
        .map(|label| (label.item_id.as_str(), label))
        .collect();
    let run_labels: Vec<Label> = run
        .iter()
        .filter_map(|item| known.get(item.item_id.as_str()).cloned().cloned())
        .collect();
    let coverage = run_labels.len() as f64 / run.len().max(1) as f64;
    assert!(
        coverage >= 0.9,
        "incomplete labels: {} of {} (coverage {:.2})",
        run_labels.len(),
        run.len(),
        coverage
    );
    run_labels
}

fn floors(section: &str) -> BTreeMap<String, f64> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("eval_floors.json");
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    value
        .get(section)
        .and_then(|part| part.as_object())
        .map(|part| {
            part.iter()
                .filter_map(|(key, value)| value.as_f64().map(|value| (key.clone(), value)))
                .collect()
        })
        .unwrap_or_default()
}

fn check<F: Fn(&str) -> Rate>(label: &str, floors: &BTreeMap<String, f64>, metric: F) {
    for (name, floor) in floors {
        let rate = metric(name);
        println!("gate {label} {name} {}", rate.display());
        assert!(
            rate.value() >= *floor || rate.total == 0,
            "gate {label} {name} {} below floor {floor}",
            rate.display()
        );
    }
}

#[test]
#[ignore = "reads the local gold set; skipped without it"]
fn extraction_eval_gate() {
    let dir = gold_dir();
    if !dir.join("labels.jsonl").exists() {
        println!("skip extraction_eval: no gold set at {dir:?}");
        return;
    }
    if labels(&dir).is_empty() {
        println!("skip extraction_eval: no labels yet (the gate fails between 0 and 90%)");
        return;
    }
    let expected = expected(&dir);
    let items = items(&dir);
    let verdicts = verdicts(&items);
    let produced: Vec<ProducedItem> = items
        .iter()
        .map(|item| ProducedItem {
            capture_id: item.capture_id.clone(),
            text: item.text.clone(),
        })
        .collect();
    let floors = floors("extraction");

    // The production run, split by era.
    for era in ["sonnet", "haiku"] {
        let run: Vec<ItemRow> = items
            .iter()
            .filter(|item| item.era == era)
            .map(|item| ItemRow {
                item_id: item.item_id.clone(),
                capture_id: item.capture_id.clone(),
                text: item.text.clone(),
                verdict: item.verdict.clone(),
                era: item.era.clone(),
            })
            .collect();
        if run.is_empty() {
            continue;
        }
        let run_labels = covered(&dir, &run);
        let metrics = extraction_metrics(&run_labels, &produced, &expected, &verdicts);
        println!("summary extraction prod/{era}");
        check(&format!("prod/{era}"), &floors, |name| match name {
            "precision" => metrics.precision,
            "useful" => metrics.useful,
            "duplicate" => metrics.duplicate,
            "wrong_state" => metrics.wrong_state,
            "recall" => metrics.recall,
            "accepted_correct_useful" => metrics.accepted_correct_useful,
            "accepted_duplicate" => metrics.accepted_duplicate,
            _ => Rate::default(),
        });
    }

    // The current model and prompt version need a recorded round.
    check_round(&dir, "extraction_eval");
    println!("extraction_eval: prod measured");
}

#[test]
#[ignore = "reads the local gold set; skipped without it"]
fn judge_eval_gate() {
    let dir = gold_dir();
    if !dir.join("labels.jsonl").exists() {
        println!("skip judge_eval: no gold set at {dir:?}");
        return;
    }
    if labels(&dir).is_empty() {
        println!("skip judge_eval: no labels yet (the gate fails between 0 and 90%)");
        return;
    }
    check_round(&dir, "judge_eval");
    let items = items(&dir);
    let floors = floors("judge");
    for era in ["sonnet", "haiku"] {
        let run: Vec<ItemRow> = items
            .iter()
            .filter(|item| item.era == era)
            .cloned()
            .collect();
        if run.is_empty() {
            continue;
        }
        let run_labels = covered(&dir, &run);
        let run_verdicts = verdicts(&run);
        let metrics = judge_metrics(&run_labels, &run_verdicts);
        println!(
            "summary judge prod/{era} kappa={:.3} matrix={:?}",
            metrics.kappa, metrics.matrix
        );
        check(&format!("judge/prod/{era}"), &floors, |name| match name {
            "accept_precision" => metrics.accept_precision,
            "bar_rate" => metrics.bar_rate,
            "human_rate" => metrics.human_rate,
            _ => Rate::default(),
        });
    }
}
