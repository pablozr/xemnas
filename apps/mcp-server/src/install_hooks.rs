//! `xemnas-mcp install-hooks [--check]`: merges the three xemnas hooks into
//! Claude Code's `settings.json` and never touches anyone else's hooks.
//!
//! Installing by hand got lost once (ADR-0019): the settings had no xemnas
//! hook for 19 days and nothing noticed. The command is idempotent, keeps a
//! timestamped backup before writing and refuses to touch invalid JSON.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// Event, subcommand and timeout of each hook, in the order they are installed.
const HOOKS: [(&str, &str, u64); 3] = [
    ("UserPromptSubmit", "prompt", 5),
    ("Stop", "stop", 30),
    ("SessionEnd", "session-end", 30),
];

/// Suffix shared by every backup the installer leaves next to the settings.
const BACKUP_MARKER: &str = "xemnas-bak-";

/// Where the settings live: `CLAUDE_CONFIG_DIR`, else `~/.claude/settings.json`.
pub fn settings_path() -> Option<PathBuf> {
    if let Some(directory) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(directory).join("settings.json"));
    }
    let home = std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|value| !value.is_empty()))?;
    Some(PathBuf::from(home).join(".claude").join("settings.json"))
}

/// Runs the command and returns the process exit code (0 ok, 1 missing, 2 bad input).
pub fn run(arguments: &[String]) -> i32 {
    let check = arguments.iter().any(|argument| argument == "--check");
    let Some(settings) = settings_path() else {
        eprintln!("install-hooks: no home directory to find settings.json");
        return 2;
    };
    if check {
        return match check_installed(&settings) {
            Ok(()) => {
                println!(
                    "install-hooks: the three hooks are installed in {}",
                    settings.display()
                );
                0
            }
            Err(failure) => {
                eprintln!("install-hooks: {failure}");
                1
            }
        };
    }
    let Ok(binary) = std::env::current_exe() else {
        eprintln!("install-hooks: cannot resolve the current executable");
        return 2;
    };
    match install(&settings, &binary) {
        Ok(report) if report.changed => {
            println!(
                "install-hooks: {} hook(s) added, {} replaced in {}",
                report.added,
                report.replaced,
                settings.display()
            );
            0
        }
        Ok(_) => {
            println!("install-hooks: already installed in {}", settings.display());
            0
        }
        Err(error) => {
            eprintln!("install-hooks: {error}");
            2
        }
    }
}

/// What the last installation changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct InstallReport {
    /// Hooks present before and after, rewritten in place.
    pub replaced: usize,
    /// Hooks that did not exist and were appended.
    pub added: usize,
    /// Whether the settings file changed.
    pub changed: bool,
}

/// Merges the xemnas hooks into `settings` pointing at `binary`.
fn install(settings: &Path, binary: &Path) -> Result<InstallReport, InstallError> {
    let original = read_settings(settings)?;
    let existed = original.is_some();
    let mut root: Value = match &original {
        Some(text) if !text.trim().is_empty() => {
            serde_json::from_str(text).map_err(|_| InstallError::InvalidJson)?
        }
        _ => json!({}),
    };
    let object = root.as_object_mut().ok_or(InstallError::InvalidJson)?;
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or(InstallError::InvalidJson)?;

    let mut report = InstallReport::default();
    for (event, subcommand, timeout) in HOOKS {
        let command = command_for(binary, subcommand);
        let groups = hooks
            .entry(event)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or(InstallError::InvalidJson)?;
        if replace_own(groups, subcommand, &command, timeout) {
            report.replaced += 1;
        } else {
            groups.push(json!({
                "hooks": [{
                    "type": "command",
                    "command": command,
                    "timeout": timeout,
                }],
            }));
            report.added += 1;
        }
    }

    let text = format!(
        "{}\n",
        serde_json::to_string_pretty(&root).map_err(|_| InstallError::InvalidJson)?
    );
    if original.as_deref() == Some(text.as_str()) {
        return Ok(report);
    }
    if existed {
        backup(settings)?;
    }
    if let Some(parent) = settings.parent() {
        fs::create_dir_all(parent).map_err(|error| InstallError::Io(error.to_string()))?;
    }
    fs::write(settings, text).map_err(|error| InstallError::Io(error.to_string()))?;
    report.changed = true;
    Ok(report)
}

/// Whether all three hooks are installed and point at an existing executable.
fn check_installed(settings: &Path) -> Result<(), CheckFailure> {
    let text = read_settings(settings)?
        .ok_or_else(|| CheckFailure::Missing(format!("{} does not exist", settings.display())))?;
    let root: Value = serde_json::from_str(&text).map_err(|_| CheckFailure::InvalidJson)?;
    let hooks = root
        .get("hooks")
        .and_then(Value::as_object)
        .ok_or_else(|| CheckFailure::Missing("no hooks object".to_string()))?;
    for (event, subcommand, _) in HOOKS {
        let command = hooks
            .get(event)
            .and_then(|groups| own_command(groups, subcommand))
            .ok_or_else(|| {
                CheckFailure::Missing(format!("{event} ({subcommand}) is not installed"))
            })?;
        let executable = executable_of(&command);
        if !Path::new(executable).is_file() {
            return Err(CheckFailure::NotExecutable(format!(
                "{event} ({subcommand}) points at a missing executable: {executable}"
            )));
        }
    }
    Ok(())
}

/// Reads the settings file; `None` when it does not exist.
fn read_settings(settings: &Path) -> Result<Option<String>, InstallError> {
    match fs::read_to_string(settings) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(InstallError::Io(error.to_string())),
    }
}

/// The command line for one hook, quoting the path only when it needs it.
///
/// Claude Code runs the hook through bash on Windows, which eats the
/// backslashes: the path is written with forward slashes.
fn command_for(binary: &Path, subcommand: &str) -> String {
    let path = binary.to_string_lossy().replace('\\', "/");
    if path.contains(' ') {
        format!("\"{path}\" hook {subcommand}")
    } else {
        format!("{path} hook {subcommand}")
    }
}

/// Rewrites the first entry of our own for `subcommand`, if any.
fn replace_own(groups: &mut [Value], subcommand: &str, command: &str, timeout: u64) -> bool {
    for group in groups.iter_mut() {
        let Some(entries) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            continue;
        };
        for entry in entries.iter_mut() {
            if !is_own_entry(entry, subcommand) {
                continue;
            }
            entry["type"] = json!("command");
            entry["command"] = json!(command);
            entry["timeout"] = json!(timeout);
            return true;
        }
    }
    false
}

/// Whether `entry` is an xemnas hook for `subcommand`, whatever its path.
fn is_own_entry(entry: &Value, subcommand: &str) -> bool {
    entry
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|command| command.contains("xemnas-mcp") && mentions(command, subcommand))
}

/// Whether a command line names the hook `subcommand` (`hook stop`, ...).
fn mentions(command: &str, subcommand: &str) -> bool {
    command.contains(&format!("hook {subcommand}"))
}

/// The command of our own entry for `subcommand` in one event, if any.
fn own_command(groups: &Value, subcommand: &str) -> Option<String> {
    groups
        .as_array()?
        .iter()
        .filter_map(|group| group.get("hooks").and_then(Value::as_array))
        .flatten()
        .filter_map(|entry| entry.get("command").and_then(Value::as_str))
        .find(|command| command.contains("xemnas-mcp") && mentions(command, subcommand))
        .map(str::to_string)
}

/// Extracts the executable path from a command line, quoted or not.
fn executable_of(command: &str) -> &str {
    let trimmed = command.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        return rest.split('"').next().unwrap_or(rest);
    }
    trimmed.split_whitespace().next().unwrap_or(trimmed)
}

/// Copies the current settings to a timestamped sibling before a write.
fn backup(settings: &Path) -> Result<(), InstallError> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let name = settings
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("settings.json");
    let target = settings.with_file_name(format!("{name}.{BACKUP_MARKER}{millis}"));
    fs::copy(settings, target)
        .map(|_| ())
        .map_err(|error| InstallError::Io(error.to_string()))
}

/// Failure installing the hooks.
#[derive(Debug, PartialEq, Eq)]
pub enum InstallError {
    /// The settings are not a JSON object.
    InvalidJson,
    /// The settings could not be read or written.
    Io(String),
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidJson => write!(
                formatter,
                "settings.json is not valid JSON; nothing written"
            ),
            Self::Io(message) => write!(formatter, "{message}"),
        }
    }
}

/// Failure verifying the hooks.
#[derive(Debug, PartialEq, Eq)]
pub enum CheckFailure {
    /// One hook is not installed.
    Missing(String),
    /// One hook points at an executable that does not exist.
    NotExecutable(String),
    /// The settings are not valid JSON.
    InvalidJson,
    /// The settings could not be read.
    Io(String),
}

impl From<InstallError> for CheckFailure {
    fn from(error: InstallError) -> Self {
        match error {
            InstallError::InvalidJson => Self::InvalidJson,
            InstallError::Io(message) => Self::Io(message),
        }
    }
}

impl std::fmt::Display for CheckFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(message) => write!(formatter, "{message}"),
            Self::NotExecutable(message) => write!(formatter, "{message}"),
            Self::InvalidJson => write!(formatter, "settings.json is not valid JSON"),
            Self::Io(message) => write!(formatter, "{message}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        backup, check_installed, install, is_own_entry, CheckFailure, InstallError, InstallReport,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_directory(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let directory = std::env::temp_dir().join(format!(
            "xemnas-install-hooks-{tag}-{}-{nanos}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).expect("create temporary directory");
        directory
    }

    fn write_settings(directory: &Path, text: &str) -> PathBuf {
        let path = directory.join("settings.json");
        fs::write(&path, text).expect("write settings");
        path
    }

    fn fake_binary(directory: &Path) -> PathBuf {
        let path = directory.join("xemnas-mcp.exe");
        fs::write(&path, b"binary").expect("write fake binary");
        path
    }

    const OTHERS: &str = r#"{
  "hooks": {
    "UserPromptSubmit": [
      { "hooks": [ { "type": "command", "command": "orca prompt hook", "timeout": 10 } ] }
    ],
    "Stop": [
      { "hooks": [ { "type": "command", "command": "node verify-on-stop.js", "timeout": 300 } ] },
      { "hooks": [ { "type": "command", "command": "orca stop hook", "timeout": 10 } ] }
    ],
    "SessionStart": [
      { "hooks": [ { "type": "command", "command": "orca start hook", "timeout": 10 } ] }
    ]
  }
}"#;

    #[test]
    fn installs_three_hooks_and_preserves_every_other_one() {
        let directory = temporary_directory("merge");
        let settings = write_settings(&directory, OTHERS);
        let binary = fake_binary(&directory);

        let report = install(&settings, &binary).expect("install");
        assert_eq!(
            report,
            InstallReport {
                added: 3,
                replaced: 0,
                changed: true
            }
        );

        let text = fs::read_to_string(&settings).expect("read");
        for other in [
            "orca prompt hook",
            "verify-on-stop.js",
            "orca stop hook",
            "orca start hook",
        ] {
            assert!(text.contains(other), "lost {other}");
        }
        for subcommand in ["prompt", "stop", "session-end"] {
            assert!(
                text.contains(&format!("hook {subcommand}")),
                "missing hook {subcommand}"
            );
        }
        let expected = binary.to_string_lossy().replace('\\', "/");
        assert!(
            text.contains(&expected),
            "the command must use forward slashes (bash on Windows): {text}"
        );
        assert!(text.contains("xemnas-mcp.exe"), "binary path missing");
    }

    #[test]
    fn a_second_run_leaves_the_file_byte_for_byte_equal() {
        let directory = temporary_directory("idempotent");
        let settings = write_settings(&directory, OTHERS);
        let binary = fake_binary(&directory);
        install(&settings, &binary).expect("first install");
        let first = fs::read_to_string(&settings).expect("read");

        let again = install(&settings, &binary).expect("second install");
        assert!(!again.changed);
        assert_eq!(again.added + again.replaced, 3);
        assert_eq!(fs::read_to_string(&settings).expect("read"), first);
    }

    #[test]
    fn invalid_json_is_left_untouched_and_reports_the_error() {
        let directory = temporary_directory("invalid");
        let broken = "{ \"hooks\": ";
        let settings = write_settings(&directory, broken);
        let binary = fake_binary(&directory);

        assert_eq!(install(&settings, &binary), Err(InstallError::InvalidJson));
        assert_eq!(fs::read_to_string(&settings).expect("read"), broken);
        let backups: Vec<_> = fs::read_dir(&directory)
            .expect("listing")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains("xemnas-bak-"))
            .collect();
        assert!(backups.is_empty(), "no backup for a refused write");
    }

    #[test]
    fn check_passes_after_install_and_names_the_missing_hook() {
        let directory = temporary_directory("check");
        let settings = write_settings(&directory, OTHERS);
        let binary = fake_binary(&directory);
        install(&settings, &binary).expect("install");
        assert_eq!(check_installed(&settings), Ok(()));

        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings).expect("read")).expect("parse");
        value["hooks"]["Stop"] = serde_json::json!([]);
        fs::write(&settings, serde_json::to_string(&value).expect("serialize")).expect("write");
        let failure = check_installed(&settings).expect_err("stop is missing");
        assert!(
            matches!(&failure, CheckFailure::Missing(message) if message.contains("Stop")),
            "unexpected failure: {failure:?}"
        );
    }

    #[test]
    fn check_fails_when_the_executable_is_gone() {
        let directory = temporary_directory("gone");
        let settings = write_settings(&directory, OTHERS);
        let binary = fake_binary(&directory);
        install(&settings, &binary).expect("install");
        fs::remove_file(&binary).expect("remove binary");

        let failure = check_installed(&settings).expect_err("missing executable");
        assert!(
            matches!(failure, CheckFailure::NotExecutable(_)),
            "unexpected failure: {failure:?}"
        );
    }

    #[test]
    fn an_old_own_entry_is_replaced_in_place() {
        let directory = temporary_directory("replace");
        let binary = fake_binary(&directory);
        let old = r#"{
  "hooks": {
    "UserPromptSubmit": [
      { "hooks": [
        { "type": "command", "command": "C:/old/xemnas-mcp.exe hook prompt", "timeout": 5 }
      ] }
    ]
  }
}"#;
        let settings = write_settings(&directory, old);
        let report = install(&settings, &binary).expect("install");
        assert_eq!(report.replaced, 1);
        assert_eq!(report.added, 2);
        let text = fs::read_to_string(&settings).expect("read");
        assert!(!text.contains("C:/old"));
        assert_eq!(text.matches("hook prompt").count(), 1);
    }

    #[test]
    fn the_backup_keeps_the_previous_bytes() {
        let directory = temporary_directory("backup");
        let settings = write_settings(&directory, OTHERS);
        backup(&settings).expect("backup");
        let backup = fs::read_dir(&directory)
            .expect("listing")
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().to_string_lossy().contains("xemnas-bak-"))
            .expect("backup file");
        assert_eq!(
            fs::read_to_string(backup.path()).expect("read backup"),
            OTHERS
        );
    }

    #[test]
    fn own_entry_detection_is_scoped_by_xemnas_and_subcommand() {
        let entry = |command: &str| serde_json::json!({ "type": "command", "command": command, "timeout": 5 });
        assert!(is_own_entry(
            &entry("C:/bin/xemnas-mcp.exe hook stop"),
            "stop"
        ));
        assert!(!is_own_entry(
            &entry("C:/bin/xemnas-mcp.exe hook session-end"),
            "stop"
        ));
        assert!(!is_own_entry(&entry("node verify-on-stop.js"), "stop"));
    }
}
