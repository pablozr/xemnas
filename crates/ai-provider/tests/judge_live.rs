//! Explicitly invoked: asks the live provider's judge about the 30 items of
//! the PM audit plus 60 items the AI judged before 2026-11-28, and prints the
//! 3×3 agreement with the recorded Sonnet verdicts and with the PM's
//! preliminary labels. Only ids and numbers are printed, never a text.
//! Double opt-in: `#[ignore]` and `XEMNAS_LIVE_JUDGE=1`.
//!
//!     $env:XEMNAS_LIVE_JUDGE = "1"
//!     cargo test --locked -p ai-provider --test judge_live -- --ignored --nocapture
//!
//! The database is opened read-only. The audit file is read, never written.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use application::analysis::ExtractorFactory;
use application::auto_approval::{
    judge_candidate_text, judge_claim_text, judge_request, parse_verdicts, review_schema,
    JudgeItem, Verdict, BATCH, REVIEW_PROMPT,
};
use application::claim_suggestions::CLAIM_PROMPT;
use application::decisions::{DecisionStatus, StoredDecision};
use application::evals::prompt_version;
use application::output_language::OutputLanguage;
use application::overview::StructuredModel;
use application::paths::AppPaths;
use application::profile::{AiSettings, FileProfileStore};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};

/// Where the PM audit lives, read-only.
const AUDIT: &str = r"C:\Users\Pablo\OpenBot\Shared\design\xemnas\core\auditoria-30.md";
/// Seed of the 60 sampled items.
const SEED: &str = "20261128";
/// Calls after which a round where every call failed stops.
const FAIL_FAST_CALLS: usize = 3;

#[derive(Clone)]
struct Row {
    item_id: String,
    project_id: String,
    title: String,
    text: String,
    near: Option<String>,
    /// The parent decision of a claim.
    parent: Option<String>,
    /// The candidate id, for a candidate.
    candidate: String,
}

fn hash_order(id: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(SEED.as_bytes());
    hasher.update(id.as_bytes());
    hasher.finalize().into()
}

fn conn(path: &Path) -> Connection {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("read-only db")
}

fn stored_verdict(db: &Connection, id: &str) -> Option<Verdict> {
    db.query_row(
        "SELECT verdict FROM auto_reviews WHERE item_id = ?1",
        [id],
        |row| row.get::<_, String>(0),
    )
    .ok()
    .and_then(|text| Verdict::parse(&text))
}

fn candidate_row(db: &Connection, id: &str) -> Option<Row> {
    db.query_row(
        "SELECT id, project_id, question, choice, rationale, confidence \
         FROM decision_candidates WHERE id = ?1",
        [id],
        |row| {
            let question: String = row.get(2)?;
            Ok(Row {
                item_id: row.get(0)?,
                project_id: row.get(1)?,
                title: question.clone(),
                text: judge_candidate_text(
                    "decision",
                    &question,
                    &row.get::<_, String>(3)?,
                    &row.get::<_, String>(4)?,
                    row.get::<_, f64>(5)?,
                    "captured",
                ),
                near: Some(question),
                parent: None,
                candidate: id.to_string(),
            })
        },
    )
    .ok()
}

fn claim_row(db: &Connection, id: &str) -> Option<Row> {
    db.query_row(
        "SELECT s.suggestion_id, s.project_id, s.kind, s.statement, s.quote, \
                d.decision_id, d.question \
         FROM claim_suggestions s LEFT JOIN engineering_decisions d ON d.decision_id = s.decision_id \
         WHERE s.suggestion_id = ?1",
        [id],
        |row| {
            let parent_question: Option<String> = row.get(6)?;
            Ok(Row {
                item_id: row.get(0)?,
                project_id: row.get(1)?,
                title: row.get(3)?,
                text: judge_claim_text(
                    &row.get::<_, String>(2)?,
                    &row.get::<_, String>(3)?,
                    &row.get::<_, String>(4)?,
                    &parent_question.clone().unwrap_or_default(),
                ),
                near: None,
                parent: row.get::<_, Option<String>>(5)?,
                candidate: String::new(),
            })
        },
    )
    .ok()
}

fn audit_ids(path: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut ids = Vec::new();
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("`id ") {
            if let Some(id) = rest.strip_suffix('`') {
                if !ids.contains(&id.to_string()) {
                    ids.push(id.to_string());
                }
            }
        }
    }
    ids
}

/// The PM's preliminary labels, by item number (1..=30), from the summary
/// table of the audit: (correct, useful, error).
fn pm_labels(path: &Path) -> BTreeMap<usize, (String, String, String)> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut labels = BTreeMap::new();
    for line in text.lines() {
        let cells: Vec<&str> = line.split('|').map(str::trim).collect();
        if cells.len() < 7 {
            continue;
        }
        let Ok(number) = cells[1].parse::<usize>() else {
            continue;
        };
        if number == 0 || number > 30 || cells[3].is_empty() || cells[4].is_empty() {
            continue;
        }
        labels.insert(
            number,
            (
                cells[3].to_string(),
                cells[4].to_string(),
                cells[5].to_string(),
            ),
        );
    }
    labels
}

/// The verdict the ficha rule derives from the PM's preliminary labels.
fn pm_expected(correct: &str, useful: &str, error: &str) -> Verdict {
    let no = |value: &str| value.trim().to_lowercase().starts_with('n');
    if no(correct) || no(useful) || error.to_lowercase().contains("duplicada") {
        return Verdict::Discarded;
    }
    if correct.trim().to_lowercase().starts_with('s') {
        return Verdict::Accepted;
    }
    Verdict::NeedsHuman
}

fn in_force(db: &Connection, project_id: &str) -> Vec<StoredDecision> {
    let Ok(mut statement) = db.prepare(
        "SELECT decision_id, candidate_id, project_id, question, choice, rationale, status, \
                confirmed_at, updated_at, created_at, version, assumptions, reconsider_when, \
                scope, consequences, qualifiers, capture_id \
         FROM engineering_decisions WHERE project_id = ?1 AND status = 'accepted'",
    ) else {
        return Vec::new();
    };
    let rows = statement.query_map([project_id], |row| {
        let status: String = row.get(6)?;
        Ok(StoredDecision {
            decision_id: row.get(0)?,
            candidate_id: row.get(1)?,
            project_id: row.get(2)?,
            project_location: String::new(),
            capture_id: row.get(16)?,
            status: DecisionStatus::parse(&status).unwrap_or(DecisionStatus::Accepted),
            question: row.get(3)?,
            choice: row.get(4)?,
            rationale: row.get(5)?,
            confirmed_at: row.get(7)?,
            updated_at: row.get(8)?,
            created_at: row.get(9)?,
            version: row.get(10)?,
            assumptions: row.get(11)?,
            reconsider_when: row.get(12)?,
            scope: row.get(13)?,
            consequences: row.get(14)?,
            qualifiers: row.get(15)?,
        })
    });
    rows.map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

#[test]
#[ignore = "calls the live provider; requires explicit user authorization"]
fn live_judge_agreement() {
    if std::env::var("XEMNAS_LIVE_JUDGE").as_deref() != Ok("1") {
        println!("live judge skipped: set XEMNAS_LIVE_JUDGE=1 to authorize the calls");
        return;
    }
    let paths = AppPaths::from_env();
    let authorized = Path::new(r"C:\Users\Pablo\AppData\Local\xemnas\settings\ai-profile.json");
    assert_eq!(paths.ai_profile, authorized, "live profile path only");

    let settings = AiSettings::new(
        FileProfileStore::new(paths.ai_profile.clone()),
        ai_provider::KeyringSecretStore::new(),
    );
    let profile = settings.load_or_seed().expect("profile");
    let secret = settings
        .secret(&profile.credential_account())
        .expect("secret store")
        .unwrap_or_default();
    let factory =
        ai_provider::ProviderFactory::new(Arc::new(ai_provider::ChatGptSession::default()));
    let model = factory
        .authorized(&profile, secret, &settings)
        .expect("authorized provider");

    let audit = Path::new(AUDIT);
    let audit_ids = audit_ids(audit);
    assert_eq!(audit_ids.len(), 30, "the audit must list 30 item ids");
    let labels = pm_labels(audit);
    let db = conn(&paths.database);

    // The 30 audit items plus 60 sampled ones (30 candidates, 30 claims).
    let mut sampled: Vec<(String, String)> = Vec::new();
    {
        let mut statement = db
            .prepare(
                "SELECT item_kind, item_id FROM auto_reviews \
                 WHERE decided_by = 'ai' AND created_at < '2026-11-28T00:00:00Z' \
                   AND item_kind IN ('candidate', 'claim')",
            )
            .expect("sample query");
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .expect("sample rows");
        for row in rows.flatten() {
            sampled.push(row);
        }
    }
    let (mut candidates, mut claims): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for (kind, id) in sampled {
        if audit_ids.contains(&id) {
            continue;
        }
        if kind == "candidate" {
            candidates.push(id);
        } else {
            claims.push(id);
        }
    }
    candidates.sort_by_key(|id| hash_order(id));
    claims.sort_by_key(|id| hash_order(id));
    let mut wanted: Vec<(String, &'static str)> =
        audit_ids.iter().map(|id| (id.clone(), "audit")).collect();
    for id in candidates.into_iter().take(30) {
        wanted.push((id, "candidate"));
    }
    for id in claims.into_iter().take(30) {
        wanted.push((id, "claim"));
    }
    println!(
        "live judge items={} audit=30 sampled={}",
        wanted.len(),
        wanted.len() - 30
    );

    let mut by_project: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    for (id, origin) in &wanted {
        let row = if *origin == "claim" {
            claim_row(&db, id)
        } else if *origin == "candidate" {
            candidate_row(&db, id)
        } else {
            // An audit item: the ledger says whether it is a claim.
            let kind: Option<String> = db
                .query_row(
                    "SELECT item_kind FROM auto_reviews WHERE item_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .ok();
            if kind.as_deref() == Some("claim") {
                claim_row(&db, id)
            } else {
                candidate_row(&db, id)
            }
        };
        let Some(row) = row else {
            println!("item missing: {id}");
            continue;
        };
        by_project
            .entry(row.project_id.clone())
            .or_default()
            .push(row);
    }

    let version = prompt_version(&[
        ("TRIAGE_PROMPT", application::extract::TRIAGE_PROMPT),
        ("SYSTEM_PROMPT", ai_provider::SYSTEM_PROMPT),
        ("CLAIM_PROMPT", CLAIM_PROMPT),
        ("REVIEW_PROMPT", REVIEW_PROMPT),
    ]);
    let mut answers: Vec<(String, Verdict)> = Vec::new();
    let (mut calls, mut chars, mut failures) = (0usize, 0usize, 0usize);
    let mut errors: BTreeMap<String, usize> = BTreeMap::new();
    let started = std::time::Instant::now();
    for (project, rows) in &by_project {
        let force = in_force(&db, project);
        for chunk in rows.chunks(BATCH) {
            let items: Vec<JudgeItem> = chunk
                .iter()
                .map(|row| JudgeItem {
                    id: row.item_id.clone(),
                    title: row.title.clone(),
                    text: row.text.clone(),
                    near: row.near.clone(),
                })
                .collect();
            // The item itself and what was born from it are not "in force".
            let own: Vec<&str> = chunk
                .iter()
                .map(|row| {
                    if row.candidate.is_empty() {
                        row.parent.as_deref().unwrap_or("")
                    } else {
                        row.candidate.as_str()
                    }
                })
                .collect();
            let force: Vec<StoredDecision> = force
                .iter()
                .filter(|decision| {
                    !own.contains(&decision.decision_id.as_str())
                        && !own.contains(&decision.candidate_id.as_str())
                })
                .cloned()
                .collect();
            let (system, user, batch_ids) = judge_request(&items, &force, OutputLanguage::ENGLISH);
            calls += 1;
            chars += system.chars().count() + user.chars().count();
            match model.complete(&system, &user, "approval_verdicts", &review_schema()) {
                Ok(answer) => {
                    for judged in parse_verdicts(&answer, &batch_ids) {
                        if let Some(at) = judged
                            .id
                            .strip_prefix('I')
                            .and_then(|number| number.parse::<usize>().ok())
                        {
                            if let Some(row) = at.checked_sub(1).and_then(|at| chunk.get(at)) {
                                answers.push((row.item_id.clone(), judged.verdict));
                            }
                        }
                    }
                }
                Err(error) => {
                    failures += 1;
                    *errors.entry(error.code().to_string()).or_default() += 1;
                    println!(
                        "judge error: project={project} code={} message={error}",
                        error.code()
                    );
                    if error.is_deferred() || (failures == calls && calls >= FAIL_FAST_CALLS) {
                        println!("provider paused or every call failed; stopping");
                        return;
                    }
                }
            }
        }
    }
    let elapsed = started.elapsed().as_secs();
    println!(
        "live judge model={:?} version={version} calls={calls} input_chars={chars} \
         est_tokens={} seconds={elapsed} errors={errors:?}",
        profile.model,
        chars / 4
    );

    let by_id: BTreeMap<&str, Verdict> = answers.iter().map(|(id, v)| (id.as_str(), *v)).collect();
    let order = [Verdict::Accepted, Verdict::Discarded, Verdict::NeedsHuman];
    let index = |verdict: Verdict| {
        order
            .iter()
            .position(|other| *other == verdict)
            .unwrap_or(2)
    };
    let (mut sonnet_matrix, mut sonnet_total) = ([[0usize; 3]; 3], 0usize);
    let (mut pm_matrix, mut pm_total) = ([[0usize; 3]; 3], 0usize);
    let mut answered_audit = 0usize;
    for (position, item_id) in audit_ids.iter().enumerate() {
        let Some(actual) = by_id.get(item_id.as_str()) else {
            continue;
        };
        answered_audit += 1;
        if let Some(stored) = stored_verdict(&db, item_id) {
            sonnet_matrix[index(stored)][index(*actual)] += 1;
            sonnet_total += 1;
        }
        if let Some((correct, useful, error)) = labels.get(&(position + 1)) {
            pm_matrix[index(pm_expected(correct, useful, error))][index(*actual)] += 1;
            pm_total += 1;
        }
    }
    let accepted = answers
        .iter()
        .filter(|(_, v)| *v == Verdict::Accepted)
        .count();
    let human = answers
        .iter()
        .filter(|(_, v)| *v == Verdict::NeedsHuman)
        .count();
    println!(
        "judge answers={} audit_answered={answered_audit} accepted={accepted} \
         human={human} ({:.3}) sonnet_total={sonnet_total} pm_total={pm_total}",
        answers.len(),
        human as f64 / answers.len().max(1) as f64
    );
    println!("judge vs sonnet matrix (rows sonnet, cols haiku) = {sonnet_matrix:?}");
    println!("judge vs pm matrix (rows pm, cols haiku) = {pm_matrix:?}");

    // Record the verdicts, never the text.
    if let Some(dir) = std::env::var_os("XEMNAS_EVAL_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(|base| PathBuf::from(base).join("xemnas").join("evals").join("e1"))
        })
    {
        let run = dir.join("runs").join("haiku").join(&version);
        let _ = std::fs::create_dir_all(&run);
        let mut body = String::new();
        for (item_id, verdict) in &answers {
            body.push_str(&format!(
                "{{\"item_id\":\"{item_id}\",\"verdict\":\"{}\"}}\n",
                verdict.as_str()
            ));
        }
        let _ = std::fs::write(run.join("judge_step0.jsonl"), body);
        let summary = format!(
            "{{\"version\":\"{version}\",\"calls\":{calls},\"chars\":{chars},\"seconds\":{elapsed},\"answers\":{},\"accepted\":{accepted},\"human\":{human}}}\n",
            answers.len()
        );
        let _ = std::fs::write(run.join("judge_step0.json"), summary);
        println!("recorded {run:?}");
    }
}
