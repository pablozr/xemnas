//! Per-run outcome counters for the hooks.
//!
//! One line per outcome in `adapter/claude-code/events/<YYYY-MM-DD>.jsonl`,
//! written in a single append of fewer than 200 bytes. Only the hook, the
//! outcome, a count and the elapsed milliseconds go in: never a session id or
//! any text. A write failure is swallowed, because a hook must never break the
//! turn (the rule in `mod.rs`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::envelope::now_rfc3339;

/// Events older than this are removed by the stop hook.
pub const RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Where the day files live.
pub fn directory(data_dir: &Path) -> PathBuf {
    data_dir.join("adapter").join("claude-code").join("events")
}

/// Records one `prompt` outcome with the elapsed milliseconds and the UTC hour.
pub fn record_prompt(data_dir: &Path, outcome: &str, ms: u128) {
    let line = format!(
        "{{\"h\":\"prompt\",\"o\":\"{}\",\"ms\":{},\"at\":\"{}\"}}",
        sanitize_outcome(outcome),
        ms,
        time_of_day()
    );
    append(data_dir, &line);
}

/// Records one `stop`/`session-end` outcome with its count and the UTC hour.
pub fn record_stop(data_dir: &Path, outcome: &str, count: usize) {
    if count == 0 {
        return;
    }
    let line = format!(
        "{{\"h\":\"stop\",\"o\":\"{}\",\"n\":{},\"at\":\"{}\"}}",
        sanitize_outcome(outcome),
        count,
        time_of_day()
    );
    append(data_dir, &line);
}

/// `HH:MM:SSZ` of the current UTC time; the day is the file name.
fn time_of_day() -> String {
    let now = now_rfc3339();
    let clock = now.get(11..19).unwrap_or("00:00:00");
    format!("{clock}Z")
}

/// Removes event files older than `retention`; failures are ignored.
pub fn prune(data_dir: &Path, retention: Duration) {
    let directory = directory(data_dir);
    let Ok(entries) = fs::read_dir(&directory) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let old = path
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > retention);
        if old {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Appends one complete line in a single write; the error never escapes.
fn append(data_dir: &Path, line: &str) {
    let _ = try_append(data_dir, &format!("{line}\n"));
}

fn try_append(data_dir: &Path, line: &str) -> std::io::Result<()> {
    let directory = directory(data_dir);
    fs::create_dir_all(&directory)?;
    let today = now_rfc3339();
    let day = today.get(..10).unwrap_or("1970-01-01");
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join(format!("{day}.jsonl")))?;
    file.write_all(line.as_bytes())
}

/// Keeps the outcome inside the fixed vocabulary of the JSONL line.
fn sanitize_outcome(outcome: &str) -> String {
    outcome
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || *character == '_')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{directory, prune, record_prompt, record_stop, RETENTION};
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn temporary_directory(tag: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("xemnas-events-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("directory");
        directory
    }

    fn lines(data_dir: &std::path::Path) -> Vec<String> {
        let directory = directory(data_dir);
        let mut files: Vec<_> = fs::read_dir(&directory)
            .expect("events")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        files.sort();
        files
            .into_iter()
            .flat_map(|path| {
                fs::read_to_string(path)
                    .expect("read")
                    .lines()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn prompt_and_stop_lines_carry_only_the_vocabulary() {
        let data_dir = temporary_directory("lines");
        record_prompt(&data_dir, "injected", 12);
        record_stop(&data_dir, "sent", 2);
        record_stop(&data_dir, "refused", 0);
        let lines = lines(&data_dir);
        assert_eq!(lines.len(), 2, "a zero count writes nothing: {lines:?}");
        assert!(lines[0].contains(r#""h":"prompt""#));
        assert!(lines[0].contains(r#""o":"injected""#));
        assert!(lines[0].contains(r#""ms":12"#));
        assert!(lines[1].contains(r#""h":"stop""#));
        assert!(lines[1].contains(r#""n":2"#));
        assert!(lines.iter().all(|line| line.len() < 200));
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn old_event_files_are_pruned() {
        let data_dir = temporary_directory("prune");
        let directory = directory(&data_dir);
        fs::create_dir_all(&directory).expect("events");
        let old = directory.join("2026-01-01.jsonl");
        let recent = directory.join("2026-01-02.jsonl");
        fs::write(&old, "{}\n").expect("old");
        fs::write(&recent, "{}\n").expect("recent");
        let old_time = SystemTime::now() - RETENTION - Duration::from_secs(86_400);
        let file = fs::File::options().write(true).open(&old).expect("open");
        file.set_modified(old_time).expect("mtime");
        prune(&data_dir, RETENTION);
        assert!(!old.exists());
        assert!(recent.exists());
        let _ = fs::remove_dir_all(&data_dir);
    }
}
