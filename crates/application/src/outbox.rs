//! Outbox drain: import captures the adapter could not deliver while the app was
//! closed.
//!
//! A capture refused with any other 4xx is kept intact in `refused/` by the
//! hook, with a `.diag.json` beside it. The drain counts that folder and
//! expires items older than [`DEFAULT_REFUSED_RETENTION`] (90 days), long
//! enough to recover from. Diagnostics in `rejected/` may carry `canonical_path` and
//! `project_candidate` so a lost capture names where it came from; the dogfood
//! report still reads only `code`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use integration_contracts::capture::{validate_envelope, CaptureEnvelope, EnvelopeValidationError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::captures::{CaptureApi, IngestError};
use crate::clock::now_rfc3339;

/// Subdirectory with items waiting to be imported.
const PENDING: &str = "pending";
/// Subdirectory with an item claimed by the current drain.
const SENDING: &str = "sending";
/// Subdirectory with successfully imported items (bounded retention).
const ACCEPTED: &str = "accepted";
/// Subdirectory with safe diagnostics for items that can never be imported.
const REJECTED: &str = "rejected";
/// Subdirectory with envelopes the app refused with a 4xx other than 403, kept
/// intact by the hook. The drain never reads, moves or deletes them.
const REFUSED: &str = "refused";
/// Subdirectory with intact items parked by older versions after repeated refusals;
/// `retry_stalled` restores them. Nothing parks new items here anymore.
const STALLED: &str = "stalled";
/// Subdirectory with intact captures of folders that are not registered projects.
/// Nothing here is deleted by age: registering the folder releases them, and the
/// only other way out is the per-root cap.
const UNREGISTERED: &str = "unregistered";
/// Index of `unregistered/`: which root each item belongs to, so a drain counts
/// and releases without reading the payloads again.
const UNREGISTERED_INDEX: &str = "index.json";
/// Most captures kept per unregistered root; past it the oldest is rejected.
pub const QUARANTINE_CAP_PER_ROOT: usize = 2000;

/// Default retention of `rejected/` diagnostics: long enough to outlive a
/// dogfood week, short enough that diagnostics cannot pile up forever.
pub const DEFAULT_REJECTED_RETENTION: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Default retention of intact envelopes in `refused/`: the user's work, kept
/// much longer than the diagnostics.
pub const DEFAULT_REFUSED_RETENTION: Duration = Duration::from_secs(90 * 24 * 60 * 60);

/// Retention and retry bounds for one drain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainPolicy {
    /// Age after which `accepted/` items are removed.
    pub accepted_retention: Duration,
    /// Age after which `rejected/` diagnostics are removed.
    pub rejected_retention: Duration,
    /// Age after which intact envelopes in `refused/` are removed.
    pub refused_retention: Duration,
}

impl DrainPolicy {
    /// Policy with the given accepted retention and the default bounds.
    pub fn new(accepted_retention: Duration) -> Self {
        Self {
            accepted_retention,
            rejected_retention: DEFAULT_REJECTED_RETENTION,
            refused_retention: DEFAULT_REFUSED_RETENTION,
        }
    }
}

/// Failure setting up or listing the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxError {
    /// Filesystem access failed for a directory-level operation.
    Io(String),
}

impl std::fmt::Display for OutboxError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(message) => write!(formatter, "outbox error: {message}"),
        }
    }
}

impl std::error::Error for OutboxError {}

impl From<io::Error> for OutboxError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

/// Outcome of one drain pass, with counts only (never capture content).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DrainReport {
    /// Items imported (fresh inserts and idempotent replays).
    pub accepted: usize,
    /// Rejected items by code (`invalid_json`, `schema_invalid`, ...).
    pub rejected: BTreeMap<String, usize>,
    /// `.json` items still waiting in `pending/` (including transient returns).
    pub pending_remaining: usize,
    /// Items moved from `sending/` back to `pending/` at the start.
    pub sending_recovered: usize,
    /// Accepted items removed by retention.
    pub pruned: usize,
    /// Rejected diagnostics removed by retention.
    pub pruned_rejected: usize,
    /// Refused envelopes (and their diagnostics) removed by retention.
    pub pruned_refused: usize,
    /// Captures waiting in `unregistered/` after this pass.
    pub quarantined: usize,
    /// Quarantined captures per root, most first. Counts only, no content.
    pub quarantined_by_root: Vec<(String, usize)>,
    /// Quarantined captures whose folder no longer exists.
    pub vanished: usize,
    /// Quarantined captures released back to `pending/` because their folder
    /// is now a registered project.
    pub released: usize,
    /// Intact envelopes in `refused/` (kept, never touched by the drain).
    pub refused: usize,
}

/// Where a quarantined capture came from, kept in `unregistered/index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct QuarantineEntry {
    root: String,
    /// Unix seconds when it was parked; orders the eviction past the cap.
    at: u64,
}

type QuarantineIndex = BTreeMap<String, QuarantineEntry>;

/// Drains the outbox under `root` into `api` with [`DrainPolicy::new`].
pub fn drain(
    root: &Path,
    api: &dyn CaptureApi,
    accepted_retention: Duration,
) -> Result<DrainReport, OutboxError> {
    drain_with(root, api, &DrainPolicy::new(accepted_retention))
}

/// Drains the outbox under `root` into `api` with an explicit policy.
pub fn drain_with(
    root: &Path,
    api: &dyn CaptureApi,
    policy: &DrainPolicy,
) -> Result<DrainReport, OutboxError> {
    let pending_dir = root.join(PENDING);
    let sending_dir = root.join(SENDING);
    let accepted_dir = root.join(ACCEPTED);
    let rejected_dir = root.join(REJECTED);
    for directory in [&pending_dir, &sending_dir, &accepted_dir, &rejected_dir] {
        fs::create_dir_all(directory)?;
    }

    let mut report = DrainReport::default();
    let mut quarantine = load_quarantine(root);
    report.released = release_registered(root, api, &mut quarantine);

    for path in json_files(&sending_dir)? {
        if let Some(filename) = file_name(&path) {
            if restore_to_pending(root, &filename, &path) {
                report.sending_recovered += 1;
            }
        }
    }

    remove_orphan_tmp(&pending_dir)?;

    let mut accepted_now: BTreeSet<String> = BTreeSet::new();
    let mut parked_roots: BTreeSet<String> = BTreeSet::new();

    for path in json_files(&pending_dir)? {
        let Some(filename) = file_name(&path) else {
            continue;
        };

        let claimed = sending_dir.join(&filename);
        match move_no_replace(&path, &claimed) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => continue,
        }

        let text = match fs::read_to_string(&claimed) {
            Ok(text) => text,
            Err(_) => {
                let _ = restore_to_pending(root, &filename, &claimed);
                continue;
            }
        };

        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                reject(
                    root,
                    &filename,
                    &claimed,
                    "invalid_json",
                    "malformed JSON",
                    None,
                    &mut report,
                );
                continue;
            }
        };

        if let Err(error) = validate_envelope(&value) {
            let detail = validation_detail(&error);
            let origin = origin_of(&value, api);
            reject(
                root,
                &filename,
                &claimed,
                "schema_invalid",
                &detail,
                origin.as_ref(),
                &mut report,
            );
            continue;
        }

        let envelope: CaptureEnvelope = match serde_json::from_value(value) {
            Ok(envelope) => envelope,
            Err(error) => {
                let detail = format!("line {}, column {}", error.line(), error.column());
                // Rare path: read the claimed file again to name the project.
                let origin = fs::read_to_string(&claimed)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .and_then(|value| origin_of(&value, api));
                reject(
                    root,
                    &filename,
                    &claimed,
                    "deserialize_failed",
                    &detail,
                    origin.as_ref(),
                    &mut report,
                );
                continue;
            }
        };

        match api.ingest(&envelope, &envelope.idempotency_key) {
            Ok(_) => {
                if accept_item(&filename, &claimed, &accepted_dir).is_ok() {
                    accepted_now.insert(filename);
                    report.accepted += 1;
                }
            }
            // `Forbidden` means the folder is not a registered project (or its path
            // cannot be resolved). Retrying every drain would only repeat the
            // refusal, but the capture is the user's work: it waits intact in
            // `unregistered/` until the folder is registered.
            Err(IngestError::Forbidden) => {
                let canonical_path = envelope.project.canonical_path;
                if park_unregistered(root, &filename, &claimed, &canonical_path, &mut quarantine) {
                    parked_roots.insert(canonical_path);
                } else {
                    let _ = restore_to_pending(root, &filename, &claimed);
                }
            }
            Err(IngestError::Storage(_)) => {
                let _ = restore_to_pending(root, &filename, &claimed);
            }
            Err(IngestError::InvalidFingerprint) => reject(
                root,
                &filename,
                &claimed,
                "invalid_fingerprint",
                "declared fingerprint does not match the content",
                Some(&origin_of_envelope(&envelope, api)),
                &mut report,
            ),
            Err(IngestError::Conflict) => reject(
                root,
                &filename,
                &claimed,
                "artifact_id_conflict",
                "payload repeats an artifact id",
                Some(&origin_of_envelope(&envelope, api)),
                &mut report,
            ),
            Err(IngestError::NotFound) => reject(
                root,
                &filename,
                &claimed,
                "ingest_not_found",
                "capture could not be located after ingest",
                Some(&origin_of_envelope(&envelope, api)),
                &mut report,
            ),
        }
    }

    // Once per root after the loop: evicting per parked item rescans the index.
    for canonical_path in &parked_roots {
        evict_over_cap(root, canonical_path, api, &mut quarantine, &mut report);
    }
    save_quarantine(root, &quarantine);
    summarize_quarantine(&quarantine, &mut report);
    report.pending_remaining = json_files(&pending_dir)?.len();
    report.pruned = prune_older(&accepted_dir, policy.accepted_retention, &accepted_now)?;
    report.pruned_rejected =
        prune_older(&rejected_dir, policy.rejected_retention, &BTreeSet::new())?;
    let refused_dir = root.join(REFUSED);
    if refused_dir.is_dir() {
        report.pruned_refused =
            prune_older(&refused_dir, policy.refused_retention, &BTreeSet::new())?;
    }
    report.refused = count_refused(root)?;
    Ok(report)
}

/// Counts the intact envelopes in `refused/` without touching them.
fn count_refused(root: &Path) -> Result<usize, OutboxError> {
    let directory = root.join(REFUSED);
    if !directory.is_dir() {
        return Ok(0);
    }
    Ok(json_files(&directory)?
        .iter()
        .filter(|path| {
            !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".diag.json"))
        })
        .count())
}

/// Moves every item parked in `stalled/` back to `pending/`, resetting its
/// attempt counter, so the next drain retries it (an explicit user action,
/// for example after registering the project).
pub fn retry_stalled(root: &Path) -> Result<usize, OutboxError> {
    let stalled_dir = root.join(STALLED);
    if !stalled_dir.is_dir() {
        return Ok(0);
    }
    fs::create_dir_all(root.join(PENDING))?;
    let mut restored = 0;
    for path in json_files(&stalled_dir)? {
        let Some(filename) = file_name(&path) else {
            continue;
        };
        if let Ok(true) = move_or_drop_duplicate(&path, &root.join(PENDING).join(&filename)) {
            restored += 1;
        }
    }
    Ok(restored)
}

/// Reads `unregistered/index.json` and reconciles it with the folder: entries
/// whose file is gone are dropped, files the index does not know are read once.
fn load_quarantine(root: &Path) -> QuarantineIndex {
    let directory = root.join(UNREGISTERED);
    if !directory.is_dir() {
        return QuarantineIndex::new();
    }
    let mut index: QuarantineIndex = fs::read_to_string(directory.join(UNREGISTERED_INDEX))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let Ok(entries) = fs::read_dir(&directory) else {
        return index;
    };
    // Names only: the listing is the hot part of a drain with a full quarantine.
    let present: BTreeSet<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.ends_with(".json") && name != UNREGISTERED_INDEX)
        .collect();
    index.retain(|name, _| present.contains(name));
    for name in present {
        if index.contains_key(&name) {
            continue;
        }
        let path = directory.join(&name);
        let root_of = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<CaptureEnvelope>(&text).ok())
            .map(|envelope| envelope.project.canonical_path);
        if let Some(root_of) = root_of {
            // The file age keeps a rebuilt index evicting the oldest first.
            let at = fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .map(seconds_since_epoch)
                .unwrap_or_else(|_| unix_seconds());
            index.insert(name, QuarantineEntry { root: root_of, at });
        }
    }
    index
}

/// Writes the index back; an empty quarantine leaves no index behind.
fn save_quarantine(root: &Path, index: &QuarantineIndex) {
    let directory = root.join(UNREGISTERED);
    let target = directory.join(UNREGISTERED_INDEX);
    if index.is_empty() {
        let _ = fs::remove_file(&target);
        return;
    }
    let Ok(text) = serde_json::to_string(index) else {
        return;
    };
    // Every app start drains; an unchanged index is not rewritten.
    if fs::read_to_string(&target).is_ok_and(|current| current == text) {
        return;
    }
    let temporary = unique_temporary(&directory, UNREGISTERED_INDEX);
    if fs::write(&temporary, text).is_err() || fs::rename(&temporary, &target).is_err() {
        let _ = fs::remove_file(&temporary);
    }
}

/// Moves a claimed item, untouched, into `unregistered/` and indexes it.
fn park_unregistered(
    root: &Path,
    filename: &str,
    claimed: &Path,
    canonical_path: &str,
    index: &mut QuarantineIndex,
) -> bool {
    let directory = root.join(UNREGISTERED);
    if fs::create_dir_all(&directory).is_err() {
        return false;
    }
    if move_or_drop_duplicate(claimed, &directory.join(filename)).is_err() {
        return false;
    }
    index.insert(
        filename.to_string(),
        QuarantineEntry {
            root: canonical_path.to_string(),
            at: unix_seconds(),
        },
    );
    true
}

/// Keeps one root at [`QUARANTINE_CAP_PER_ROOT`] items: the oldest ones are
/// rejected with `quarantine_full`, the only way a quarantined capture is lost.
fn evict_over_cap(
    root: &Path,
    canonical_path: &str,
    api: &dyn CaptureApi,
    index: &mut QuarantineIndex,
    report: &mut DrainReport,
) {
    let mut of_root: Vec<(u64, &String)> = index
        .iter()
        .filter(|(_, entry)| entry.root == canonical_path)
        .map(|(name, entry)| (entry.at, name))
        .collect();
    if of_root.len() <= QUARANTINE_CAP_PER_ROOT {
        return;
    }
    of_root.sort();
    let excess = of_root.len() - QUARANTINE_CAP_PER_ROOT;
    let evicted: Vec<String> = of_root
        .into_iter()
        .take(excess)
        .map(|(_, name)| name.clone())
        .collect();
    for name in evicted {
        let path = root.join(UNREGISTERED).join(&name);
        let origin = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| origin_of(&value, api));
        reject(
            root,
            &name,
            &path,
            "quarantine_full",
            "too many captures of an unregistered project; the oldest was dropped",
            origin.as_ref(),
            report,
        );
        index.remove(&name);
    }
}

/// Moves back to `pending/` every quarantined item whose root is now a
/// registered project: one lookup per distinct root, no payload read.
fn release_registered(root: &Path, api: &dyn CaptureApi, index: &mut QuarantineIndex) -> usize {
    let roots: BTreeSet<&str> = index.values().map(|entry| entry.root.as_str()).collect();
    let registered: BTreeSet<String> = roots
        .into_iter()
        .filter(|candidate| api.is_registered(candidate))
        .map(str::to_string)
        .collect();
    if registered.is_empty() {
        return 0;
    }
    let mut released = 0;
    index.retain(|name, entry| {
        if !registered.contains(&entry.root) {
            return true;
        }
        let from = root.join(UNREGISTERED).join(name);
        match move_or_drop_duplicate(&from, &root.join(PENDING).join(name)) {
            Ok(moved) => {
                released += usize::from(moved);
                false
            }
            Err(_) => true,
        }
    });
    released
}

/// Counts per root and how many captures belong to roots missing on disk.
fn summarize_quarantine(index: &QuarantineIndex, report: &mut DrainReport) {
    let mut by_root: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in index.values() {
        *by_root.entry(entry.root.as_str()).or_insert(0) += 1;
    }
    report.quarantined = index.len();
    report.vanished = by_root
        .iter()
        .filter(|(path, _)| !Path::new(path).exists())
        .map(|(_, count)| count)
        .sum();
    let mut sorted: Vec<(String, usize)> = by_root
        .into_iter()
        .map(|(path, count)| (path.to_string(), count))
        .collect();
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    report.quarantined_by_root = sorted;
}

fn unix_seconds() -> u64 {
    seconds_since_epoch(SystemTime::now())
}

fn seconds_since_epoch(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// Moves an accepted item and stamps the acceptance time on it.
fn accept_item(filename: &str, claimed: &Path, accepted_dir: &Path) -> io::Result<()> {
    let accepted = accepted_dir.join(filename);
    match move_no_replace(claimed, &accepted) {
        Ok(true) => {
            let _ = stamp_modified(&accepted, SystemTime::now());
            Ok(())
        }
        Ok(false) => fs::remove_file(claimed),
        Err(error) => Err(error),
    }
}

/// Sets a file's modification time, used as its acceptance timestamp.
fn stamp_modified(path: &Path, time: SystemTime) -> io::Result<()> {
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(time)
}

/// Builds a unique temporary sibling name for `filename` inside `directory`.
fn unique_temporary(directory: &Path, filename: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    directory.join(format!("{filename}.{}.{}.tmp", std::process::id(), unique))
}

/// Where a rejected capture came from, written into the safe diagnostic once
/// the JSON parsed far enough to name the project.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RejectOrigin {
    /// The project path the envelope declared.
    canonical_path: String,
    /// The path itself or the nearest registered ancestor (at most 8 levels).
    project_candidate: Option<String>,
}

/// Writes the safe diagnostic for a rejected item and removes the claimed file.
fn reject(
    root: &Path,
    filename: &str,
    claimed: &Path,
    code: &str,
    detail: &str,
    origin: Option<&RejectOrigin>,
    report: &mut DrainReport,
) {
    let rejected_file = root.join(REJECTED).join(filename);
    let temporary = unique_temporary(&root.join(REJECTED), filename);
    let mut diagnostic = json!({
        "filename": filename,
        "code": code,
        "detail": detail,
        "rejected_at": now_rfc3339(),
    });
    if let Some(origin) = origin {
        diagnostic["canonical_path"] = json!(origin.canonical_path);
        diagnostic["project_candidate"] = json!(origin.project_candidate);
    }
    let Ok(text) = serde_json::to_string_pretty(&diagnostic) else {
        let _ = restore_to_pending(root, filename, claimed);
        return;
    };
    if fs::write(&temporary, text).is_err() {
        let _ = restore_to_pending(root, filename, claimed);
        return;
    }
    match move_no_replace(&temporary, &rejected_file) {
        Ok(true) => {
            let _ = fs::remove_file(claimed);
            *report.rejected.entry(code.to_string()).or_insert(0) += 1;
        }
        Ok(false) => {
            let _ = fs::remove_file(&temporary);
            let _ = fs::remove_file(claimed);
            *report.rejected.entry(code.to_string()).or_insert(0) += 1;
        }
        Err(_) => {
            let _ = fs::remove_file(&temporary);
            let _ = restore_to_pending(root, filename, claimed);
        }
    }
}

/// Origin of a value that parsed as JSON, when it names the project.
fn origin_of(value: &Value, api: &dyn CaptureApi) -> Option<RejectOrigin> {
    let canonical_path = value.get("project")?.get("canonical_path")?.as_str()?;
    Some(origin(canonical_path, api))
}

/// Origin of an envelope that already deserialized.
fn origin_of_envelope(envelope: &CaptureEnvelope, api: &dyn CaptureApi) -> RejectOrigin {
    origin(&envelope.project.canonical_path, api)
}

fn origin(canonical_path: &str, api: &dyn CaptureApi) -> RejectOrigin {
    RejectOrigin {
        canonical_path: canonical_path.to_string(),
        project_candidate: nearest_registered(canonical_path, api),
    }
}

/// The path itself or its nearest ancestor (at most 8 levels) that the API
/// accepts as a registered project now.
fn nearest_registered(canonical_path: &str, api: &dyn CaptureApi) -> Option<String> {
    let mut candidate = Some(PathBuf::from(canonical_path));
    for _ in 0..=8 {
        let path = candidate?;
        let text = path.to_string_lossy();
        if api.is_registered(&text) {
            return Some(text.into_owned());
        }
        candidate = path.parent().map(Path::to_path_buf);
    }
    None
}

/// Moves a claimed file back to `pending/`.
fn restore_to_pending(root: &Path, filename: &str, source: &Path) -> bool {
    let pending = root.join(PENDING).join(filename);
    match move_no_replace(source, &pending) {
        Ok(true) => true,
        Ok(false) => fs::remove_file(source).is_ok(),
        Err(_) => false,
    }
}

/// Returns a safe validation detail: schema keywords and counts only.
fn validation_detail(error: &EnvelopeValidationError) -> String {
    if let Some(schema_detail) = error.schema_detail() {
        return format!("schema: {schema_detail}");
    }
    format!(
        "keywords: {}; errors: {}",
        error.keywords().join(","),
        error.error_count()
    )
}

/// Lists `*.json` files in `dir`, sorted for deterministic processing.
fn json_files(dir: &Path) -> Result<Vec<PathBuf>, OutboxError> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let is_json = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
        if path.is_file() && is_json {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Removes `*.tmp` files left by an interrupted writer.
fn remove_orphan_tmp(dir: &Path) -> Result<(), OutboxError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let is_tmp = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().ends_with(".tmp"));
        if path.is_file() && is_tmp {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

/// Removes `*.json` items older than `retention`, skipping `exempt` names (for
/// `accepted/`, the items accepted in this pass).
fn prune_older(
    dir: &Path,
    retention: Duration,
    exempt: &BTreeSet<String>,
) -> Result<usize, OutboxError> {
    let mut pruned = 0;
    let now = SystemTime::now();
    for path in json_files(dir)? {
        let Some(filename) = file_name(&path) else {
            continue;
        };
        if exempt.contains(&filename) {
            continue;
        }
        let Ok(modified) = fs::metadata(&path).and_then(|metadata| metadata.modified()) else {
            continue;
        };
        let Ok(age) = now.duration_since(modified) else {
            continue;
        };
        if age > retention && fs::remove_file(&path).is_ok() {
            pruned += 1;
        }
    }
    Ok(pruned)
}

/// Returns the file name of `path` as a `String`, if it is valid UTF-8.
fn file_name(path: &Path) -> Option<String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// Moves `from` to `to`; when `to` already holds the same item, `from` is the
/// duplicate and is removed. `Ok(true)` only when `from` actually moved.
fn move_or_drop_duplicate(from: &Path, to: &Path) -> io::Result<bool> {
    let moved = move_no_replace(from, to)?;
    if !moved {
        let _ = fs::remove_file(from);
    }
    Ok(moved)
}

/// Renames `from` to `to` without deleting an existing destination.
fn move_no_replace(from: &Path, to: &Path) -> io::Result<bool> {
    match fs::metadata(to) {
        Ok(metadata) if metadata.is_file() => return Ok(false),
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("destination {} is not a regular file", to.display()),
            ))
        }
        Err(_) => {}
    }
    fs::rename(from, to)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::{drain, retry_stalled, unique_temporary, DrainReport, OutboxError};
    use crate::captures::{CaptureApi, IngestError, IngestOutcome, Receipt};
    use integration_contracts::capture::{artifact_fingerprint, CaptureEnvelope};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime};

    const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);

    fn temporary_directory(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let directory = std::env::temp_dir().join(format!(
            "xemnas-outbox-{tag}-{}-{nanos}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).expect("create temporary directory");
        directory
    }

    fn filename() -> String {
        format!("{}.json", "a".repeat(64))
    }

    fn valid_envelope_json(idempotency_key: &str, canonical_path: &str) -> String {
        let content = "synthetic content";
        serde_json::json!({
            "schema_version": 1,
            "capture_id": "018f2d3c-4b5a-7c6d-8e9f-000000000001",
            "idempotency_key": idempotency_key,
            "source": {
                "adapter": "opencode",
                "adapter_version": "0.0.0",
                "session_id": "session-1",
                "message_id": "message-1"
            },
            "project": { "canonical_path": canonical_path },
            "observed_at": "2026-01-01T00:00:00Z",
            "artifacts": [{
                "artifact_id": "018f2d3c-4b5a-7c6d-8e9f-000000000101",
                "kind": "user_text",
                "content": content,
                "metadata": {},
                "fingerprint": artifact_fingerprint(content)
            }]
        })
        .to_string()
    }

    fn write_pending(root: &Path, filename: &str, content: &str) -> PathBuf {
        let path = root.join("pending").join(filename);
        fs::create_dir_all(path.parent().expect("parent")).expect("create pending");
        fs::write(&path, content).expect("write pending");
        path
    }

    fn set_mtime(path: &Path, time: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .expect("open for mtime")
            .set_modified(time)
            .expect("set mtime");
    }

    #[derive(Default)]
    struct AcceptingApi {
        seen: Mutex<HashMap<String, Receipt>>,
    }

    impl AcceptingApi {
        fn seen_count(&self) -> usize {
            self.seen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len()
        }
    }

    impl CaptureApi for AcceptingApi {
        fn ingest(
            &self,
            envelope: &CaptureEnvelope,
            idempotency_key: &str,
        ) -> Result<IngestOutcome, IngestError> {
            let mut seen = self
                .seen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(receipt) = seen.get(idempotency_key) {
                return Ok(IngestOutcome {
                    receipt: receipt.clone(),
                    replayed: true,
                });
            }
            let receipt = Receipt {
                capture_id: envelope.capture_id.clone(),
                idempotency_key: idempotency_key.to_string(),
                received_at: "2026-01-01T00:00:00Z".to_string(),
                artifact_count: envelope.artifacts.len() as i64,
            };
            seen.insert(idempotency_key.to_string(), receipt.clone());
            Ok(IngestOutcome {
                receipt,
                replayed: false,
            })
        }

        fn receipt(&self, _capture_id: &str) -> Result<Receipt, IngestError> {
            Err(IngestError::NotFound)
        }
    }

    struct FailingApi(IngestError);

    impl CaptureApi for FailingApi {
        fn ingest(
            &self,
            _envelope: &CaptureEnvelope,
            _idempotency_key: &str,
        ) -> Result<IngestOutcome, IngestError> {
            Err(self.0.clone())
        }

        fn receipt(&self, _capture_id: &str) -> Result<Receipt, IngestError> {
            Err(IngestError::NotFound)
        }
    }

    #[test]
    fn accepts_valid_envelope_and_dedupes_on_the_second_drain() {
        let root = temporary_directory("accept");
        let api = AcceptingApi::default();
        let name = filename();
        write_pending(&root, &name, &valid_envelope_json("key-1", "C:/proj"));

        let first = drain(&root, &api, RETENTION).expect("drain");
        assert_eq!(first.accepted, 1);
        assert_eq!(first.pending_remaining, 0);
        assert!(root.join("accepted").join(&name).exists());
        assert_eq!(api.seen_count(), 1);

        fs::copy(
            root.join("accepted").join(&name),
            root.join("pending").join(&name),
        )
        .expect("copy back");
        let second = drain(&root, &api, RETENTION).expect("drain");
        assert_eq!(second.accepted, 1, "replay is still an accepted item");
        assert_eq!(second.pending_remaining, 0);
        assert_eq!(api.seen_count(), 1, "deduplicated by idempotency key");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_json_is_rejected_without_envelope_content() {
        let root = temporary_directory("invalid-json");
        let name = filename();
        write_pending(&root, &name, "{ \"secret\": \"SECRET_MARKER_XYZ\", broken ");

        let report = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(report.rejected.get("invalid_json"), Some(&1));
        let diagnostic = fs::read_to_string(root.join("rejected").join(&name)).expect("diagnostic");
        assert!(diagnostic.contains("invalid_json"));
        assert!(
            !diagnostic.contains("SECRET_MARKER_XYZ"),
            "diagnostic must not carry the envelope content: {diagnostic}"
        );
        assert!(
            !diagnostic.contains("canonical_path") && !diagnostic.contains("project_candidate"),
            "invalid JSON has no project to name: {diagnostic}"
        );
        assert!(!root.join("pending").join(&name).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn schema_invalid_is_rejected_with_keywords_and_without_instance() {
        let root = temporary_directory("schema-invalid");
        let name = filename();
        let mut value: serde_json::Value =
            serde_json::from_str(&valid_envelope_json("key-1", "C:/proj")).expect("parse");
        value["observed_at"] = serde_json::json!("SECRET_MARKER_XYZ");
        write_pending(&root, &name, &value.to_string());

        let report = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(report.rejected.get("schema_invalid"), Some(&1));
        let diagnostic = fs::read_to_string(root.join("rejected").join(&name)).expect("diagnostic");
        assert!(diagnostic.contains("keywords"));
        assert!(
            !diagnostic.contains("SECRET_MARKER_XYZ"),
            "diagnostic must not carry the instance: {diagnostic}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn transient_failure_returns_the_item_to_pending() {
        let root = temporary_directory("transient");
        let name = filename();
        write_pending(&root, &name, &valid_envelope_json("key-1", "C:/proj"));

        let error = IngestError::Storage("busy".to_string());
        let report = drain(&root, &FailingApi(error), RETENTION).expect("drain");
        assert_eq!(report.accepted, 0);
        assert_eq!(report.pending_remaining, 1);
        assert!(root.join("pending").join(&name).exists());
        assert!(!root.join("sending").join(&name).exists());
        assert!(!root.join("rejected").join(&name).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejected_items_are_recorded_with_the_right_code() {
        for (error, code) in [
            (IngestError::Conflict, "artifact_id_conflict"),
            (IngestError::NotFound, "ingest_not_found"),
            (IngestError::InvalidFingerprint, "invalid_fingerprint"),
        ] {
            let root = temporary_directory("reject-code");
            let name = filename();
            write_pending(&root, &name, &valid_envelope_json("key-1", "C:/proj"));

            let report = drain(&root, &FailingApi(error), RETENTION).expect("drain");
            assert_eq!(report.rejected.get(code), Some(&1), "code {code}");
            assert_eq!(report.accepted, 0);
            let diagnostic =
                fs::read_to_string(root.join("rejected").join(&name)).expect("diagnostic");
            assert!(
                diagnostic.contains(code),
                "diagnostic for {code}: {diagnostic}"
            );
            assert!(!root.join("pending").join(&name).exists());
            assert!(!root.join("sending").join(&name).exists());
            let leftovers: Vec<_> = fs::read_dir(root.join("rejected"))
                .expect("rejected dir")
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(leftovers.is_empty(), "no temporary left behind");

            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn rejected_diagnostics_use_unique_temporary_names() {
        let root = temporary_directory("tmp-name");
        let directory = root.join("rejected");
        fs::create_dir_all(&directory).expect("rejected dir");
        let name = filename();

        let first = unique_temporary(&directory, &name);
        let second = unique_temporary(&directory, &name);

        let first_name = first
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .into_owned();
        let second_name = second
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .into_owned();
        assert!(first_name.starts_with(&format!("{name}.")));
        assert!(first_name.ends_with(".tmp"));
        assert!(first_name.contains(&format!(".{}.", std::process::id())));
        assert_ne!(first_name, second_name);
        assert_eq!(first.parent(), Some(directory.as_path()));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sending_is_recovered_and_imported() {
        let root = temporary_directory("recover");
        let api = AcceptingApi::default();
        let name = filename();
        let sending = root.join("sending");
        fs::create_dir_all(&sending).expect("create sending");
        fs::write(sending.join(&name), valid_envelope_json("key-1", "C:/proj"))
            .expect("write sending");

        let report = drain(&root, &api, RETENTION).expect("drain");
        assert_eq!(report.sending_recovered, 1);
        assert_eq!(report.accepted, 1);
        assert!(root.join("accepted").join(&name).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn orphan_tmp_is_removed_and_non_json_is_kept() {
        let root = temporary_directory("tmp");
        fs::create_dir_all(root.join("pending")).expect("pending");
        fs::write(root.join("pending").join("orphan.tmp"), "leftover").expect("tmp");
        fs::write(root.join("pending").join("notes.txt"), "keep me").expect("notes");

        let report = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(report.pending_remaining, 0);
        assert!(!root.join("pending").join("orphan.tmp").exists());
        assert!(root.join("pending").join("notes.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn retention_prunes_old_accepted_only() {
        let root = temporary_directory("retention");
        for directory in ["accepted", "rejected"] {
            fs::create_dir_all(root.join(directory)).expect("directory");
        }
        let old = root.join("accepted").join("old.json");
        let recent = root.join("accepted").join("recent.json");
        let rejected = root.join("rejected").join("keep.json");
        for path in [&old, &recent, &rejected] {
            fs::write(path, "{}").expect("write");
        }
        let ten_days_ago = SystemTime::now() - Duration::from_secs(10 * 24 * 60 * 60);
        for path in [&old, &rejected] {
            set_mtime(path, ten_days_ago);
        }

        let report = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(report.pruned, 1);
        assert!(!old.exists(), "old accepted item must be pruned");
        assert!(recent.exists(), "recent accepted item stays");
        assert!(rejected.exists(), "rejected diagnostics are never pruned");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_old_pending_item_is_not_pruned_right_after_acceptance() {
        let root = temporary_directory("accept-age");
        let name = filename();
        let pending = write_pending(&root, &name, &valid_envelope_json("key-1", "C:/proj"));
        set_mtime(
            &pending,
            SystemTime::now() - Duration::from_secs(30 * 24 * 60 * 60),
        );

        let report = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(report.accepted, 1);
        assert_eq!(
            report.pruned, 0,
            "a freshly accepted item must not be pruned"
        );
        assert!(root.join("accepted").join(&name).exists());

        let _ = fs::remove_dir_all(&root);
    }

    /// Rejects every item with `error` and reports `registered` as projects.
    struct RejectingApi {
        error: IngestError,
        registered: Vec<String>,
    }

    impl CaptureApi for RejectingApi {
        fn ingest(
            &self,
            _envelope: &CaptureEnvelope,
            _idempotency_key: &str,
        ) -> Result<IngestOutcome, IngestError> {
            Err(self.error.clone())
        }

        fn receipt(&self, _capture_id: &str) -> Result<Receipt, IngestError> {
            Err(IngestError::NotFound)
        }

        fn is_registered(&self, canonical_path: &str) -> bool {
            self.registered.iter().any(|path| path == canonical_path)
        }
    }

    #[test]
    fn a_rejected_diagnostic_names_the_project_and_its_registered_ancestor() {
        let root = temporary_directory("origin");
        let name = filename();
        write_pending(&root, &name, &valid_envelope_json("key-1", "C:/proj/sub"));
        let api = RejectingApi {
            error: IngestError::InvalidFingerprint,
            registered: vec!["C:/proj".to_string()],
        };

        drain(&root, &api, RETENTION).expect("drain");
        let diagnostic: Value = serde_json::from_str(
            &fs::read_to_string(root.join("rejected").join(&name)).expect("diagnostic"),
        )
        .expect("json");
        assert_eq!(diagnostic["canonical_path"], json!("C:/proj/sub"));
        assert_eq!(diagnostic["project_candidate"], json!("C:/proj"));
        assert_eq!(diagnostic["code"], json!("invalid_fingerprint"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_rejected_diagnostic_without_a_registered_ancestor_says_null() {
        let root = temporary_directory("origin-none");
        let name = filename();
        write_pending(&root, &name, &valid_envelope_json("key-1", "C:/nope/sub"));
        let api = RejectingApi {
            error: IngestError::InvalidFingerprint,
            registered: Vec::new(),
        };

        drain(&root, &api, RETENTION).expect("drain");
        let diagnostic: Value = serde_json::from_str(
            &fs::read_to_string(root.join("rejected").join(&name)).expect("diagnostic"),
        )
        .expect("json");
        assert_eq!(diagnostic["canonical_path"], json!("C:/nope/sub"));
        assert!(diagnostic["project_candidate"].is_null());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refused_envelopes_are_counted_and_never_touched() {
        let root = temporary_directory("refused");
        let refused = root.join("refused");
        fs::create_dir_all(&refused).expect("refused dir");
        fs::write(refused.join("a.json"), "{}").expect("envelope");
        fs::write(refused.join("a.diag.json"), "{}").expect("diag");

        let report = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(report.refused, 1, "only the envelope is counted");
        assert!(refused.join("a.json").exists());
        assert!(refused.join("a.diag.json").exists());
        assert!(!root.join("pending").join("a.json").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn refused_envelopes_expire_after_ninety_days() {
        let root = temporary_directory("refused-retention");
        let refused = root.join("refused");
        fs::create_dir_all(&refused).expect("refused dir");
        let old = refused.join("old.json");
        let old_diag = refused.join("old.diag.json");
        let recent = refused.join("recent.json");
        for path in [&old, &old_diag, &recent] {
            fs::write(path, "{}").expect("write");
        }
        let old_time =
            SystemTime::now() - super::DEFAULT_REFUSED_RETENTION - Duration::from_secs(86_400);
        for path in [&old, &old_diag] {
            set_mtime(path, old_time);
        }

        let report = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(report.pruned_refused, 2);
        assert!(!old.exists(), "the old envelope is removed");
        assert!(!old_diag.exists(), "its diagnostic goes with it");
        assert!(recent.exists(), "a recent envelope stays");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejected_write_failure_leaves_the_item_pending() {
        let root = temporary_directory("reject-failure");
        let name = filename();
        write_pending(&root, &name, &valid_envelope_json("key-1", "C:/proj"));
        fs::create_dir_all(root.join("rejected").join(&name)).expect("blocking directory");

        let report = drain(
            &root,
            &FailingApi(IngestError::InvalidFingerprint),
            RETENTION,
        )
        .expect("drain");
        assert!(report.rejected.is_empty());
        assert!(
            root.join("pending").join(&name).exists(),
            "item is not lost"
        );
        assert!(!root.join("sending").join(&name).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn outbox_error_display_is_stable() {
        let error = OutboxError::Io("boom".to_string());
        assert!(error.to_string().contains("boom"));
        let _: &dyn std::error::Error = &error;
        let _ = DrainReport::default();
    }

    /// Accepts only the paths in `registered`; refuses the rest as `Forbidden`.
    #[derive(Default)]
    struct RegistryApi {
        registered: Mutex<Vec<String>>,
        accepting: AcceptingApi,
    }

    impl RegistryApi {
        fn register(&self, path: &str) {
            self.registered
                .lock()
                .expect("registry")
                .push(path.to_string());
        }
    }

    impl CaptureApi for RegistryApi {
        fn ingest(
            &self,
            envelope: &CaptureEnvelope,
            idempotency_key: &str,
        ) -> Result<IngestOutcome, IngestError> {
            if !self.is_registered(&envelope.project.canonical_path) {
                return Err(IngestError::Forbidden);
            }
            self.accepting.ingest(envelope, idempotency_key)
        }

        fn receipt(&self, _capture_id: &str) -> Result<Receipt, IngestError> {
            Err(IngestError::NotFound)
        }

        fn is_registered(&self, canonical_path: &str) -> bool {
            self.registered
                .lock()
                .expect("registry")
                .iter()
                .any(|path| path == canonical_path)
        }
    }

    fn numbered(n: usize) -> String {
        format!("{n:064x}.json")
    }

    #[test]
    fn unregistered_project_waits_intact_in_quarantine() {
        let root = temporary_directory("unregistered");
        let name = filename();
        let payload = valid_envelope_json("key-1", "C:/proj");
        write_pending(&root, &name, &payload);

        let report = drain(&root, &FailingApi(IngestError::Forbidden), RETENTION).expect("drain");
        assert!(report.rejected.is_empty(), "nothing is rejected");
        assert_eq!((report.accepted, report.pending_remaining), (0, 0));
        assert_eq!(report.quarantined, 1);
        assert_eq!(report.quarantined_by_root, [("C:/proj".to_string(), 1)]);
        assert_eq!(
            fs::read_to_string(root.join("unregistered").join(&name)).expect("payload"),
            payload,
            "the payload is kept as it was"
        );
        assert!(!root.join("pending").join(&name).exists());
        assert!(!root.join("rejected").join(&name).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn registering_the_folder_releases_and_imports_the_captures() {
        let root = temporary_directory("release");
        let api = RegistryApi::default();
        write_pending(&root, &numbered(1), &valid_envelope_json("k1", "C:/a"));
        write_pending(&root, &numbered(2), &valid_envelope_json("k2", "C:/b"));

        let first = drain(&root, &api, RETENTION).expect("drain");
        assert_eq!((first.quarantined, first.released), (2, 0));

        api.register("C:/a");
        let second = drain(&root, &api, RETENTION).expect("drain");
        assert_eq!(second.released, 1);
        assert_eq!(second.accepted, 1);
        assert_eq!(second.quarantined_by_root, [("C:/b".to_string(), 1)]);
        assert!(root.join("accepted").join(numbered(1)).exists());
        assert!(root.join("unregistered").join(numbered(2)).exists());
        assert!(!root.join("unregistered").join(numbered(1)).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_that_vanished_stays_in_quarantine_and_is_counted() {
        let root = temporary_directory("vanished");
        let missing = root
            .join("gone")
            .to_string_lossy()
            .replace(char::from(92), "/");
        let present = root.to_string_lossy().replace(char::from(92), "/");
        write_pending(&root, &numbered(1), &valid_envelope_json("k1", &missing));
        write_pending(&root, &numbered(2), &valid_envelope_json("k2", &present));

        let report = drain(&root, &RegistryApi::default(), RETENTION).expect("drain");
        assert_eq!((report.quarantined, report.vanished), (2, 1));
        assert!(root.join("unregistered").join(numbered(1)).exists());
        assert!(report.rejected.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_root_over_the_cap_rejects_its_oldest_captures() {
        let root = temporary_directory("cap");
        let api = RegistryApi::default();
        let total = super::QUARANTINE_CAP_PER_ROOT + 3;
        for n in 0..total {
            write_pending(&root, &numbered(n), &valid_envelope_json("k", "C:/a"));
        }
        write_pending(
            &root,
            &numbered(total),
            &valid_envelope_json("k", "C:/other"),
        );

        let report = drain(&root, &api, RETENTION).expect("drain");
        assert_eq!(report.rejected.get("quarantine_full"), Some(&3));
        assert_eq!(
            report.quarantined_by_root,
            [
                ("C:/a".to_string(), super::QUARANTINE_CAP_PER_ROOT),
                ("C:/other".to_string(), 1)
            ]
        );
        assert_eq!(report.quarantined, super::QUARANTINE_CAP_PER_ROOT + 1);
        let diagnostic =
            fs::read_to_string(root.join("rejected").join(report_oldest_rejected(&root)))
                .expect("diagnostic");
        assert!(diagnostic.contains("quarantine_full"));

        let _ = fs::remove_dir_all(&root);
    }

    fn report_oldest_rejected(root: &Path) -> String {
        let mut names: Vec<String> = fs::read_dir(root.join("rejected"))
            .expect("rejected dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names.remove(0)
    }

    #[test]
    fn a_full_quarantine_with_no_registration_costs_little_to_drain() {
        let root = temporary_directory("quarantine-latency");
        let api = RegistryApi::default();
        for n in 0..super::QUARANTINE_CAP_PER_ROOT {
            write_pending(&root, &numbered(n), &valid_envelope_json("k", "C:/a"));
        }
        let first = drain(&root, &api, RETENTION).expect("fill the quarantine");
        assert_eq!(first.quarantined, super::QUARANTINE_CAP_PER_ROOT);

        let started = std::time::Instant::now();
        let again = drain(&root, &api, RETENTION).expect("drain again");
        let elapsed = started.elapsed();
        assert_eq!(again.quarantined, super::QUARANTINE_CAP_PER_ROOT);
        assert_eq!(again.released, 0);
        eprintln!("quarantine drain with 2000 parked: {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(200),
            "draining an unchanged quarantine of 2000 took {elapsed:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn storage_failures_keep_retrying_without_parking() {
        let root = temporary_directory("storage-retry");
        let name = filename();
        write_pending(&root, &name, &valid_envelope_json("key-1", "C:/proj"));
        let failing = FailingApi(IngestError::Storage("busy".to_string()));
        for _ in 0..8 {
            let report = drain(&root, &failing, RETENTION).expect("drain");
            assert_eq!(report.pending_remaining, 1);
        }
        assert!(!root.join("stalled").join(&name).exists());
        let _ = fs::remove_dir_all(&root);
    }

    fn park_legacy_stalled(root: &Path, name: &str, content: &str) {
        let stalled = root.join("stalled");
        fs::create_dir_all(&stalled).expect("stalled dir");
        fs::write(stalled.join(name), content).expect("stalled item");
    }

    #[test]
    fn retry_restores_items_parked_by_older_versions() {
        let root = temporary_directory("stall-legacy");
        let name = filename();
        park_legacy_stalled(&root, &name, &valid_envelope_json("key-1", "C:/proj"));

        assert_eq!(retry_stalled(&root).expect("retry"), 1);
        assert!(root.join("pending").join(&name).exists());
        assert!(!root.join("stalled").join(&name).exists());
        let accepted = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(accepted.accepted, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_newer_pending_item_supersedes_its_stalled_copy_on_retry() {
        let root = temporary_directory("stall-superseded");
        let name = filename();
        park_legacy_stalled(&root, &name, &valid_envelope_json("key-1", "C:/proj"));
        let newer = valid_envelope_json("key-1", "C:/newer");
        write_pending(&root, &name, &newer);

        assert_eq!(retry_stalled(&root).expect("retry"), 0);
        assert!(!root.join("stalled").join(&name).exists());
        assert_eq!(
            fs::read_to_string(root.join("pending").join(&name)).expect("pending"),
            newer
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn retry_without_stalled_directory_is_a_no_op() {
        let root = temporary_directory("no-stalled");
        assert_eq!(retry_stalled(&root).expect("retry"), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejected_diagnostics_older_than_the_retention_are_pruned() {
        let root = temporary_directory("rejected-retention");
        let rejected = root.join("rejected");
        fs::create_dir_all(&rejected).expect("rejected dir");
        let old = rejected.join("old.json");
        let recent = rejected.join("recent.json");
        fs::write(&old, "{}").expect("old");
        fs::write(&recent, "{}").expect("recent");
        set_mtime(
            &old,
            SystemTime::now() - Duration::from_secs(31 * 24 * 60 * 60),
        );

        let report = drain(&root, &AcceptingApi::default(), RETENTION).expect("drain");
        assert_eq!(report.pruned_rejected, 1);
        assert!(!old.exists());
        assert!(recent.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
