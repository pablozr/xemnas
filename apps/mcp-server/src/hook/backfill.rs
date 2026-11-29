//! `hook backfill`: re-reads Claude Code transcripts through the same pipeline
//! as `Stop` and puts the envelopes in the outbox (never a POST), so the app
//! imports them at its own pace.
//!
//! Two filters (ticket 32):
//! - `--rejected-dir <dir>` walks every transcript from the beginning and keeps
//!   only the envelopes whose `sha256(idempotency_key)` names a file in the
//!   rejected folder; the checkpoint is neither read nor written.
//! - `--since <YYYY-MM-DD>` resumes each session from its checkpoint, skipping
//!   transcripts touched less than ten minutes ago so it never competes with a
//!   live hook.
//!
//! Dry-run is the default: nothing is written without `--apply`. The report is
//! counts only, plus the resolved roots, which is the list needed to decide
//! which folders to register.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use application::{AppPaths, CaptureEnvelope};
use serde_json::Value;

use super::deliver;
use super::envelope::{build_envelope, now_rfc3339};
use super::root::Roots;
use super::stop::{self, Checkpoint, MAX_ROOT_LOOKUPS};
use super::transcript::{self, Turn};
use super::worktree::Worktrees;

/// A transcript touched less than this ago may still be growing.
const IDLE_SECONDS: u64 = 10 * 60;

/// What one run did.
#[derive(Debug, Default)]
struct Report {
    transcripts: usize,
    built: usize,
    matched: usize,
    missing: usize,
    written: usize,
    by_root: BTreeMap<String, usize>,
    matched_names: BTreeSet<String>,
}

/// One envelope and the root it resolved to.
struct Built {
    root: String,
    envelope: CaptureEnvelope,
}

/// Runs the command and returns the exit code (0 ok, 2 usage or I/O error).
pub fn run(arguments: &[String]) -> i32 {
    let mut rejected: Option<PathBuf> = None;
    let mut since: Option<String> = None;
    let mut apply = false;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--apply" => apply = true,
            "--rejected-dir" => {
                index += 1;
                rejected = arguments.get(index).map(PathBuf::from);
            }
            "--since" => {
                index += 1;
                since = arguments.get(index).cloned();
            }
            other => {
                eprintln!("backfill: unknown argument {other}");
                return 2;
            }
        }
        index += 1;
    }
    match (rejected, since) {
        (Some(directory), None) => backfill_rejected(&directory, apply),
        (None, Some(date)) => backfill_since(&date, apply),
        _ => {
            eprintln!(
                "usage: xemnas-mcp hook backfill (--rejected-dir <dir> | --since <YYYY-MM-DD>) [--apply]"
            );
            2
        }
    }
}

/// Rebuilds the envelopes named by the diagnostics in `directory`.
fn backfill_rejected(directory: &Path, apply: bool) -> i32 {
    let rejected = match rejected_names(directory) {
        Ok(names) => names,
        Err(error) => {
            eprintln!("backfill: cannot read {}: {error}", directory.display());
            return 2;
        }
    };
    let Some(files) = transcripts() else {
        eprintln!("backfill: no Claude Code projects folder");
        return 2;
    };
    let pending = AppPaths::from_env().outbox_dir.join("pending");
    let mut report = Report::default();
    for path in files {
        let Some((cwd, session)) = identity(&path) else {
            continue;
        };
        let Ok(scanned) = transcript::scan(&path, 0, usize::MAX) else {
            continue;
        };
        report.transcripts += 1;
        for built in envelopes(&session, &cwd, &turns_of(scanned.turns)) {
            report.built += 1;
            let name = deliver::envelope_name(&built.envelope);
            if !rejected.contains(&name) {
                continue;
            }
            report.matched += 1;
            report.matched_names.insert(name);
            *report.by_root.entry(built.root.clone()).or_insert(0) += 1;
            if let Err(code) = write_built(&pending, &built, apply, &mut report) {
                return code;
            }
        }
    }
    report.missing = rejected.len().saturating_sub(report.matched_names.len());
    print_report(&report, apply, true);
    0
}

/// Resumes every idle transcript touched since `date`, from its checkpoint.
fn backfill_since(date: &str, apply: bool) -> i32 {
    let Some(start) = day_start_seconds(date) else {
        eprintln!("backfill: invalid date {date}; expected YYYY-MM-DD");
        return 2;
    };
    let Some(files) = transcripts() else {
        eprintln!("backfill: no Claude Code projects folder");
        return 2;
    };
    let paths = AppPaths::from_env();
    let pending = paths.outbox_dir.join("pending");
    let now = unix_seconds(SystemTime::now());
    let mut report = Report::default();
    for path in files {
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let modified = metadata
            .modified()
            .ok()
            .map(unix_seconds)
            .unwrap_or_default();
        if modified < start || now.saturating_sub(modified) <= IDLE_SECONDS {
            continue;
        }
        let Some((cwd, session)) = identity(&path) else {
            continue;
        };
        let checkpoint_path = stop::checkpoint_path(&paths.data_dir, &session);
        let known = stop::load(&checkpoint_path);
        let Ok(scanned) = transcript::scan(
            &path,
            known.as_ref().map_or(0, |known| known.offset),
            usize::MAX,
        ) else {
            continue;
        };
        report.transcripts += 1;
        let mut turns = scanned.turns;
        // The checkpoint points at the last consumed turn; skip re-reading it.
        if turns.first().map(|turn| &turn.prompt_uuid)
            == known.as_ref().map(|known| &known.last_prompt_uuid)
        {
            turns.remove(0);
        }
        let groups = stop::group(turns);
        let checkpoint = groups.last().map(|group| Checkpoint {
            offset: group.last_start,
            last_prompt_uuid: group.last_uuid.clone(),
        });
        let turns: Vec<Turn> = groups.into_iter().map(|group| group.turn).collect();
        for built in envelopes(&session, &cwd, &turns) {
            report.built += 1;
            *report.by_root.entry(built.root.clone()).or_insert(0) += 1;
            if let Err(code) = write_built(&pending, &built, apply, &mut report) {
                return code;
            }
        }
        if apply {
            if let Some(checkpoint) = checkpoint {
                if let Err(error) = stop::save(&checkpoint_path, &checkpoint) {
                    eprintln!("backfill: cannot save the checkpoint: {error}");
                    return 2;
                }
            }
        }
    }
    report.matched = report.built;
    print_report(&report, apply, false);
    0
}

/// Writes one envelope to `pending/` in apply mode; the exit code on failure.
fn write_built(pending: &Path, built: &Built, apply: bool, report: &mut Report) -> Result<(), i32> {
    if !apply {
        return Ok(());
    }
    deliver::write_envelope(pending, &built.envelope).map_err(|error| {
        eprintln!(
            "backfill: cannot write {}: {error}",
            built.envelope.idempotency_key
        );
        2
    })?;
    report.written += 1;
    Ok(())
}

/// Builds one envelope per turn group, resolving the root like `Stop` does.
fn envelopes(session_id: &str, cwd: &str, turns: &[Turn]) -> Vec<Built> {
    let mut roots = Roots::new(cwd, MAX_ROOT_LOOKUPS);
    let mut worktrees: HashMap<String, Worktrees> = HashMap::new();
    let mut built = Vec::new();
    for turn in turns {
        let edited: Vec<String> = turn.edits.iter().map(|edit| edit.path.clone()).collect();
        let root = roots.root_for(&edited, &turn.touched);
        let worktrees = worktrees
            .entry(root.clone())
            .or_insert_with(|| Worktrees::new(&root));
        if let Some(envelope) = build_envelope(session_id, &root, worktrees, turn, now_rfc3339()) {
            built.push(Built { root, envelope });
        }
    }
    built
}

/// The opening turn of each group, with the trivial turns folded in.
fn turns_of(turns: Vec<Turn>) -> Vec<Turn> {
    stop::group(turns)
        .into_iter()
        .map(|group| group.turn)
        .collect()
}

fn print_report(report: &Report, apply: bool, rejected: bool) {
    println!(
        "backfill ({})",
        if apply {
            "apply"
        } else {
            "dry-run: nothing written"
        }
    );
    println!("transcripts read: {}", report.transcripts);
    println!("envelopes built: {}", report.built);
    if rejected {
        println!("envelopes matched: {}", report.matched);
        println!("rejected names not found: {}", report.missing);
    }
    println!("by root:");
    for (root, count) in &report.by_root {
        println!("  {root}: {count}");
    }
    if apply {
        println!("written to pending: {}", report.written);
    }
}

/// The `sha256(idempotency_key)` stems of the diagnostics in `directory`.
fn rejected_names(directory: &Path) -> std::io::Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".json") {
            if !stem.ends_with(".diag") {
                names.insert(stem.to_string());
            }
        }
    }
    Ok(names)
}

/// Every `*.jsonl` under the Claude Code projects folder, without `subagents/`.
/// Honours `CLAUDE_CONFIG_DIR`, like `install-hooks`.
fn transcripts() -> Option<Vec<PathBuf>> {
    let root = if let Some(config) =
        std::env::var_os("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty())
    {
        PathBuf::from(config).join("projects")
    } else {
        let home = std::env::var_os("USERPROFILE")
            .filter(|value| !value.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))?;
        PathBuf::from(home).join(".claude").join("projects")
    };
    let mut files = Vec::new();
    collect(&root, &mut files);
    files.sort();
    Some(files)
}

fn collect(directory: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "subagents") {
                continue;
            }
            collect(&path, files);
        } else if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            files.push(path);
        }
    }
}

/// `(cwd, session_id)` from the first lines that carry them.
fn identity(path: &Path) -> Option<(String, String)> {
    let file = File::open(path).ok()?;
    let mut session = None;
    for line in BufReader::new(file).lines().take(200) {
        let Ok(line) = line else { break };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if session.is_none() {
            session = value
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if let Some(cwd) = value.get("cwd").and_then(Value::as_str) {
            let session = session.or_else(|| {
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .map(str::to_string)
            })?;
            return Some((cwd.to_string(), session));
        }
    }
    None
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// UTC midnight of `YYYY-MM-DD`, in seconds since the epoch.
fn day_start_seconds(date: &str) -> Option<u64> {
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    u64::try_from(days).ok()?.checked_mul(86_400)
}

/// Days since 1970-01-01 of a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::{day_start_seconds, days_from_civil, identity};
    use std::io::Write;

    #[test]
    fn the_since_date_becomes_utc_midnight() {
        assert_eq!(day_start_seconds("1970-01-01"), Some(0));
        assert_eq!(
            day_start_seconds("2026-11-08"),
            Some(days_from_civil(2026, 11, 8) as u64 * 86_400)
        );
        assert_eq!(day_start_seconds("2026-13-01"), None);
        assert_eq!(day_start_seconds("2026-11"), None);
        assert_eq!(day_start_seconds("not a date"), None);
    }

    #[test]
    fn identity_reads_the_cwd_and_the_session_from_any_line() {
        let directory =
            std::env::temp_dir().join(format!("xemnas-backfill-identity-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("dir");
        let path = directory.join("s.jsonl");
        let mut file = std::fs::File::create(&path).expect("file");
        writeln!(file, "{}", serde_json::json!({ "type": "summary" })).expect("line");
        writeln!(
            file,
            "{}",
            serde_json::json!({ "type": "user", "cwd": "C:/proj", "sessionId": "s1" })
        )
        .expect("line");
        assert_eq!(
            identity(&path),
            Some(("C:/proj".to_string(), "s1".to_string()))
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}
