//! Claude Code hooks: `xemnas-mcp hook prompt` injects context on every user
//! prompt, `xemnas-mcp hook stop` captures the finished exchanges and
//! `xemnas-mcp hook session-end` flushes the one held back.
//!
//! A hook must never break or block Claude Code: every path exits 0, prints
//! nothing on failure and writes at most one sanitized line (ids and counts,
//! never prompt or content text) to stderr.

pub mod backfill;
pub mod deliver;
pub mod envelope;
pub mod events;
pub mod prompt;
pub mod root;
pub mod stop;
pub mod transcript;
pub mod worktree;

use std::io::Read;

use serde_json::Value;

/// Largest hook payload read from stdin.
const MAX_INPUT_BYTES: u64 = 8 * 1024 * 1024;

/// Runs the hook `subcommand` (`prompt`, `stop` or `session-end`) over the JSON on stdin.
pub fn run(subcommand: &str) {
    // A panic message could carry content; hooks stay silent instead.
    std::panic::set_hook(Box::new(|_| {}));
    let outcome = std::panic::catch_unwind(|| handle(subcommand));
    if outcome.is_err() {
        eprintln!("xemnas hook: internal error");
    }
}

fn handle(subcommand: &str) {
    let mut input = String::new();
    let read = std::io::stdin()
        .take(MAX_INPUT_BYTES)
        .read_to_string(&mut input);
    let Some(event) = read
        .ok()
        .and_then(|_| serde_json::from_str::<Value>(&input).ok())
    else {
        eprintln!("xemnas hook: invalid input");
        return;
    };
    let paths = application::AppPaths::from_env();
    match subcommand {
        "prompt" => {
            let started = std::time::Instant::now();
            match prompt::execute(&event, &paths.runtime_dir) {
                Ok(report) => {
                    if let Some(line) = report.line {
                        println!("{line}");
                    }
                    events::record_prompt(
                        &paths.data_dir,
                        report.outcome.as_str(),
                        started.elapsed().as_millis(),
                    );
                }
                Err(reason) => {
                    let outcome = if reason == "timeout" {
                        "timeout"
                    } else {
                        "error"
                    };
                    events::record_prompt(&paths.data_dir, outcome, started.elapsed().as_millis());
                    eprintln!("xemnas hook: prompt {reason}");
                }
            }
        }
        "stop" | "session-end" => {
            match stop::execute(&event, &paths, subcommand == "session-end") {
                Ok(report) => {
                    events::record_stop(&paths.data_dir, "sent", report.sent);
                    events::record_stop(&paths.data_dir, "queued", report.queued);
                    events::record_stop(&paths.data_dir, "parked", report.skipped);
                    events::record_stop(&paths.data_dir, "refused", report.refused);
                }
                Err(reason) => {
                    // Input problems are not loss; only a capture that could
                    // not be stored (or an unsaved checkpoint) is operational.
                    let outcome = match reason {
                        "invalid input" | "transcript unreadable" => "input_error",
                        "checkpoint not saved" => "checkpoint_error",
                        _ => "failed",
                    };
                    events::record_stop(&paths.data_dir, outcome, 1);
                    eprintln!("xemnas hook: {subcommand} {reason}");
                }
            }
        }
        _ => eprintln!("xemnas hook: unknown subcommand"),
    }
}
