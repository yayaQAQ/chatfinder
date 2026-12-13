//! How long each coding agent keeps its own session transcripts on disk.
//!
//! The archive only holds what was imported; once an agent prunes a transcript
//! that was never scanned, it is gone. Of the agents we read, only Claude Code
//! deletes old sessions on its own (`cleanupPeriodDays` in
//! `~/.claude/settings.json`, default 30 days, run at startup). Codex keeps
//! rollouts under `~/.codex/sessions` until the user removes them
//! (`history.max_bytes` caps only the prompt log `history.jsonl`), and neither
//! Pi Desktop nor DeepSeek Harness exposes an age-based cleanup.

use serde::Serialize;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const CLAUDE_KEY: &str = "cleanupPeriodDays";
pub const CLAUDE_DEFAULT_DAYS: i64 = 30;
/// Claude Code rejects 0 (older versions treated it as "keep nothing").
const MIN_DAYS: i64 = 1;
/// Ten years is the advertised ceiling; anything above that is still accepted
/// by Claude Code, but a typo like 365000 is more likely than intent.
const MAX_DAYS: i64 = 36500;

#[derive(Debug, Serialize, Clone)]
pub struct AgentRetention {
    pub tool: String,
    pub label: String,
    /// "configurable" — we can change it here; "keeps_forever" — the agent
    /// never prunes sessions by age; "unknown" — no documented setting.
    pub policy: String,
    pub default_days: Option<i64>,
    /// Value currently in effect, when the agent has one.
    pub configured_days: Option<i64>,
    pub config_path: Option<String>,
    /// The config file exists and parses.
    pub readable: bool,
    /// Error from reading the config file (malformed JSON, permission denied).
    pub error: Option<String>,
}

fn claude_settings_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".claude").join("settings.json"))
}

fn resolve_claude_path(path: Option<&str>) -> Option<PathBuf> {
    match path {
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => claude_settings_path(),
    }
}

/// Missing file is fine (Claude Code falls back to its default); malformed
/// JSON is not — writing over it would discard whatever the user had there.
fn read_settings(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if raw.trim().is_empty() {
        return Ok(Some(Map::new()));
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err("settings.json is not a JSON object".into()),
        Err(e) => Err(format!("settings.json is not valid JSON: {e}")),
    }
}

fn days_from(map: &Map<String, Value>) -> Option<i64> {
    map.get(CLAUDE_KEY).and_then(Value::as_i64)
}

fn claude_status(path: Option<PathBuf>) -> AgentRetention {
    let mut out = AgentRetention {
        tool: "claude-code".into(),
        label: "Claude Code".into(),
        policy: "configurable".into(),
        default_days: Some(CLAUDE_DEFAULT_DAYS),
        configured_days: None,
        config_path: path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        readable: false,
        error: None,
    };
    let Some(path) = path else { return out };
    match read_settings(&path) {
        Ok(Some(map)) => {
            out.readable = true;
            out.configured_days = days_from(&map);
        }
        Ok(None) => {}
        Err(e) => out.error = Some(e),
    }
    out
}

fn fixed(tool: &str, label: &str, policy: &str) -> AgentRetention {
    AgentRetention {
        tool: tool.into(),
        label: label.into(),
        policy: policy.into(),
        default_days: None,
        configured_days: None,
        config_path: None,
        readable: false,
        error: None,
    }
}

/// `days: None` removes the key, restoring Claude Code's built-in default.
/// Every other key in the file is kept as-is (and in its original order).
fn write_claude_days(path: &Path, days: Option<i64>, allow_shorter: bool) -> Result<(), String> {
    if let Some(d) = days {
        if !(MIN_DAYS..=MAX_DAYS).contains(&d) {
            return Err(format!("days must be between {MIN_DAYS} and {MAX_DAYS}"));
        }
        // The UI asks first; this is the backstop so nothing shortens the
        // window — and makes Claude Code delete transcripts — by accident.
        if d < CLAUDE_DEFAULT_DAYS && !allow_shorter {
            return Err(format!(
                "{d} days is shorter than Claude Code's default of {CLAUDE_DEFAULT_DAYS}; confirmation required"
            ));
        }
    }
    let mut map = match read_settings(path)? {
        Some(map) => map,
        None => {
            // Only create the file next to an existing Claude install. In a
            // sandboxed build `~` is the app container, and a settings.json
            // there would silently do nothing.
            if !path.parent().is_some_and(Path::is_dir) {
                return Err(format!("{} not found", path.display()));
            }
            Map::new()
        }
    };
    match days {
        Some(d) => {
            map.insert(CLAUDE_KEY.into(), Value::from(d));
        }
        None => {
            map.remove(CLAUDE_KEY);
        }
    }
    let mut body = serde_json::to_string_pretty(&Value::Object(map)).map_err(|e| e.to_string())?;
    body.push('\n');
    // Written in place rather than via temp-file + rename: a sandboxed build
    // that was handed this one file through the picker can't create siblings.
    std::fs::write(path, body).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn retention_status(claude_path: Option<String>) -> Vec<AgentRetention> {
    vec![
        claude_status(resolve_claude_path(claude_path.as_deref())),
        fixed("codex", "Codex CLI", "keeps_forever"),
        fixed("pi", "Pi Desktop", "unknown"),
        fixed("deepseek-harness", "DeepSeek Harness", "unknown"),
    ]
}

#[tauri::command]
pub fn retention_set_claude_days(
    days: Option<i64>,
    allow_shorter: bool,
    claude_path: Option<String>,
) -> Result<AgentRetention, String> {
    let path = resolve_claude_path(claude_path.as_deref())
        .ok_or_else(|| "home directory not found".to_string())?;
    write_claude_days(&path, days, allow_shorter)?;
    Ok(claude_status(Some(path)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("chatfinder-retention-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_days_and_keeps_every_other_key_in_order() {
        let dir = tmp_dir("keep");
        let path = dir.join("settings.json");
        std::fs::write(&path, r#"{"env":{"B":"2","A":"1"},"permissions":{"deny":["X"]},"model":"opus"}"#).unwrap();

        write_claude_days(&path, Some(3650), false).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        let map = read_settings(&path).unwrap().unwrap();
        assert_eq!(days_from(&map), Some(3650));
        let keys: Vec<_> = map.keys().cloned().collect();
        assert_eq!(keys, ["env", "permissions", "model", CLAUDE_KEY]);
        assert!(raw.find("\"B\"").unwrap() < raw.find("\"A\"").unwrap(), "nested order preserved");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn shorter_than_default_needs_confirmation() {
        let dir = tmp_dir("shorter");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{}").unwrap();

        assert!(write_claude_days(&path, Some(7), false).is_err());
        assert_eq!(days_from(&read_settings(&path).unwrap().unwrap()), None);

        write_claude_days(&path, Some(7), true).unwrap();
        assert_eq!(days_from(&read_settings(&path).unwrap().unwrap()), Some(7));
        assert!(write_claude_days(&path, Some(0), true).is_err(), "0 is never allowed");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn clearing_restores_the_default_and_malformed_files_are_left_alone() {
        let dir = tmp_dir("clear");
        let path = dir.join("settings.json");
        std::fs::write(&path, r#"{"cleanupPeriodDays":3650,"model":"opus"}"#).unwrap();
        write_claude_days(&path, None, false).unwrap();
        let map = read_settings(&path).unwrap().unwrap();
        assert_eq!(days_from(&map), None);
        assert!(map.contains_key("model"));

        std::fs::write(&path, "{ not json").unwrap();
        assert!(write_claude_days(&path, Some(3650), false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn creates_the_file_only_inside_an_existing_claude_dir() {
        let dir = tmp_dir("create");
        let path = dir.join("settings.json");
        write_claude_days(&path, Some(365), false).unwrap();
        assert_eq!(days_from(&read_settings(&path).unwrap().unwrap()), Some(365));

        let missing = dir.join("no-such-dir").join("settings.json");
        assert!(write_claude_days(&missing, Some(365), false).is_err());
        assert!(!missing.exists());
        std::fs::remove_dir_all(dir).ok();
    }
}
