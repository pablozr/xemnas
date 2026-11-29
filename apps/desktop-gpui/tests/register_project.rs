//! `xemnas --register-project <dir>`: registers a folder and releases its
//! quarantined captures without opening the window.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn temporary_directory(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let directory = std::env::temp_dir().join(format!(
        "xemnas-register-{tag}-{}-{nanos}-{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).expect("create temporary directory");
    directory
}

fn envelope(project: &Path) -> Value {
    let content = "conteudo de teste do registro";
    let fingerprint: String = Sha256::digest(content.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    json!({
        "schema_version": 1,
        "capture_id": "018f2d3c-4b5a-7c6d-8e9f-000000000001",
        "idempotency_key": "register-project-key",
        "source": {
            "adapter": "claude-code",
            "adapter_version": "0.0.0",
            "session_id": "session-1",
            "message_id": "message-1",
        },
        "project": { "canonical_path": project.to_string_lossy().replace('\\', "/") },
        "observed_at": "2026-01-01T00:00:00Z",
        "artifacts": [{
            "artifact_id": "018f2d3c-4b5a-7c6d-8e9f-000000000101",
            "kind": "user_text",
            "content": content,
            "metadata": {},
            "fingerprint": fingerprint,
        }],
    })
}

fn xemnas(data_dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xemnas"))
        .args(args)
        .env("XEMNAS_DATA_DIR", data_dir)
        .env_remove("XEMNAS_OUTBOX_DIR")
        .output()
        .expect("run xemnas")
}

#[test]
fn registers_a_folder_and_releases_its_quarantined_captures() {
    let root = temporary_directory("folder");
    let data = root.join("data");
    let project = root.join("proj");
    std::fs::create_dir_all(&project).expect("project dir");
    let pending = data.join("outbox").join("pending");
    std::fs::create_dir_all(&pending).expect("pending");
    let name = format!("{}.json", "a".repeat(64));
    std::fs::write(
        pending.join(&name),
        serde_json::to_vec(&envelope(&project)).expect("serialize"),
    )
    .expect("write envelope");

    let output = xemnas(&data, &["--register-project", &project.to_string_lossy()]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("registered"), "stdout: {stdout}");

    assert!(!pending.join(&name).exists(), "the item leaves pending/");
    assert!(
        data.join("outbox").join("accepted").join(&name).exists(),
        "the item is imported"
    );
    let database = rusqlite::Connection::open(data.join("state").join("app.db")).expect("database");
    let receipts: i64 = database
        .query_row("SELECT count(*) FROM capture_receipts", [], |row| {
            row.get(0)
        })
        .expect("count receipts");
    assert_eq!(receipts, 1, "the capture is persisted");
    let injection: String = database
        .query_row(
            "SELECT mode FROM project_context_settings \
             WHERE project_id = (SELECT id FROM projects LIMIT 1)",
            [],
            |row| row.get(0),
        )
        .expect("context settings");
    assert_eq!(injection, "inject", "a new project injects by default");

    let again = xemnas(&data, &["--register-project", &project.to_string_lossy()]);
    assert!(again.status.success());
    assert!(String::from_utf8_lossy(&again.stdout).contains("already registered"));

    let missing = root.join("missing");
    let absent = xemnas(&data, &["--register-project", &missing.to_string_lossy()]);
    assert!(absent.status.success(), "a missing folder is not an error");
    assert!(String::from_utf8_lossy(&absent.stdout).contains("folder does not exist"));

    let _ = std::fs::remove_dir_all(&root);
}
