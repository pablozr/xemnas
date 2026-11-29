//! Delivery of capture envelopes: the local API first, the outbox as fallback.
//!
//! Follows `adapters/opencode/src/client.ts` and `outbox.ts`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use application::CaptureEnvelope;
use sha2::{Digest, Sha256};

use super::envelope::now_rfc3339;
use crate::backend::endpoint;

/// Timeout of one `POST /v1/captures`.
const POST_TIMEOUT: Duration = Duration::from_secs(2);

/// What happened to one envelope.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The app accepted it (2xx).
    Sent,
    /// The app was unavailable; it waits in `outbox/pending`.
    Queued,
    /// The app refused it (4xx): retrying the same envelope cannot help. A 403
    /// (folder not registered) is also parked in `outbox/pending`, where the next
    /// drain moves it to the quarantine until the folder is registered. Any
    /// other status is kept intact in `outbox/refused` with its diagnostic.
    Rejected(u16),
    /// Neither the app nor the outbox took it.
    Failed,
}

/// Sends envelopes to the running app, falling back to `outbox/pending`.
pub struct Sender {
    /// Port and token; cleared on the first unavailable answer so the rest of
    /// the run goes straight to the outbox instead of waiting on timeouts.
    endpoint: Option<(u16, String)>,
    client: Option<reqwest::blocking::Client>,
    pending_dir: PathBuf,
    refused_dir: PathBuf,
}

impl Sender {
    /// Sender for the app whose runtime files are in `runtime_dir`.
    pub fn new(runtime_dir: &Path, outbox_dir: &Path) -> Self {
        let endpoint = endpoint(runtime_dir);
        let client = endpoint.as_ref().and_then(|_| {
            reqwest::blocking::Client::builder()
                .timeout(POST_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()
        });
        Self {
            endpoint,
            client,
            pending_dir: outbox_dir.join("pending"),
            refused_dir: outbox_dir.join("refused"),
        }
    }

    /// Parks `envelope` in `outbox/pending` without a request, for a folder the
    /// app already refused in this run.
    pub fn park(&self, envelope: &CaptureEnvelope) -> std::io::Result<()> {
        write_envelope(&self.pending_dir, envelope)
    }

    /// Keeps an envelope the app refused with a 4xx other than 403 intact in
    /// `outbox/refused`, with a small `.diag.json` beside it. Nothing is lost:
    /// the folder is never drained, only counted.
    pub fn refuse(&self, envelope: &CaptureEnvelope, status: u16) -> std::io::Result<()> {
        write_refused(&self.refused_dir, envelope, status)
    }

    /// Delivers `envelope`: 2xx advances, 4xx stops, anything else is queued.
    pub fn send(&mut self, envelope: &CaptureEnvelope) -> Outcome {
        if let (Some((port, token)), Some(client)) = (&self.endpoint, &self.client) {
            let response = client
                .post(format!("http://127.0.0.1:{port}/v1/captures"))
                .bearer_auth(token)
                .header("Idempotency-Key", &envelope.idempotency_key)
                .json(envelope)
                .send();
            match response.map(|response| response.status().as_u16()) {
                Ok(200..=299) => return Outcome::Sent,
                // The app quarantines it on the next drain; if it cannot be
                // stored, the turn is not consumed.
                Ok(403) => {
                    return match self.park(envelope) {
                        Ok(()) => Outcome::Rejected(403),
                        Err(_) => Outcome::Failed,
                    };
                }
                Ok(status @ 400..=499) => return Outcome::Rejected(status),
                _ => self.endpoint = None,
            }
        }
        match write_envelope(&self.pending_dir, envelope) {
            Ok(()) => Outcome::Queued,
            Err(_) => Outcome::Failed,
        }
    }
}

/// Writes `<dir>/<sha256hex(idempotency_key)>.json` through a temporary file
/// and a rename, so the app never sees a partial file and the same key
/// overwrites the same file.
pub(crate) fn write_envelope(directory: &Path, envelope: &CaptureEnvelope) -> std::io::Result<()> {
    std::fs::create_dir_all(directory)?;
    write_atomically(
        directory,
        &format!("{}.json", envelope_name(envelope)),
        &envelope_bytes(envelope)?,
    )
}

/// Keeps the envelope and a `{status, at}` diagnostic, both named by its hash.
fn write_refused(directory: &Path, envelope: &CaptureEnvelope, status: u16) -> std::io::Result<()> {
    write_envelope(directory, envelope)?;
    let diagnostic = serde_json::json!({ "status": status, "at": now_rfc3339() });
    let bytes = serde_json::to_vec(&diagnostic).map_err(std::io::Error::other)?;
    write_atomically(
        directory,
        &format!("{}.diag.json", envelope_name(envelope)),
        &bytes,
    )
}

/// `sha256(idempotency_key)` as lowercase hex.
pub(crate) fn envelope_name(envelope: &CaptureEnvelope) -> String {
    Sha256::digest(envelope.idempotency_key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The envelope as JSON plus the trailing newline the app expects.
fn envelope_bytes(envelope: &CaptureEnvelope) -> std::io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(envelope).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write_atomically(directory: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = directory.join(format!("{name}.{}.tmp", std::process::id()));
    let result = std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, directory.join(name)));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}
