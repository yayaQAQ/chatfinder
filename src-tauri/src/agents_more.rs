// Further local coding agents, beside the ones in `agent_scan`: OpenCode,
// Gemini CLI, GitHub Copilot CLI, Qoder and Antigravity (agy). Each parser
// produces the same block stream as the Claude Code reader — tool calls under
// the names the reader knows (Bash / Read / Write / Edit / Grep / Glob /
// WebSearch / WebFetch / Patch), results paired by call id, thinking kept,
// CLI-injected text as "meta" — so they render through the same UI.

use crate::agent_scan::{
    build_title, into_message, is_synthetic_local_wrapper, no_extra_dirs, parse_claude_code_session,
    tool_result_block, tool_use_block, Block, ToolDef,
};
use crate::models::{NormalizedConversation, NormalizedMessage, TokenUsage};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

pub(crate) fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            tool: "opencode",
            label: "OpenCode",
            dir: opencode_dir,
            file_suffix: "",
            parse: |_| None,
            extra_dirs: no_extra_dirs,
            multi: Some(read_opencode_store),
        },
        ToolDef {
            tool: "gemini",
            label: "Gemini CLI",
            dir: gemini_dir,
            file_suffix: ".json|.jsonl",
            parse: parse_gemini_session,
            extra_dirs: no_extra_dirs,
            multi: None,
        },
        ToolDef {
            tool: "copilot",
            label: "GitHub Copilot CLI",
            dir: copilot_dir,
            file_suffix: "events.jsonl",
            parse: parse_copilot_session,
            extra_dirs: no_extra_dirs,
            multi: None,
        },
        ToolDef {
            tool: "qoder",
            label: "Qoder",
            dir: qoder_dir,
            file_suffix: ".jsonl",
            parse: parse_qoder_session,
            extra_dirs: qoder_extra_dirs,
            multi: None,
        },
        ToolDef {
            tool: "antigravity",
            label: "Antigravity",
            dir: antigravity_dir,
            file_suffix: "transcript_full.jsonl",
            parse: parse_antigravity_session,
            extra_dirs: antigravity_extra_dirs,
            multi: None,
        },
    ]
}

// ─── Resume commands ─────────────────────────────────────────────────────────

/// A session id as one shell word. Ids are normally `[A-Za-z0-9_-]`, so this
/// is almost always the id itself; anything else is single-quoted.
fn shell_word(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// The agent's own session id and the bare command that reopens it, for every
/// platform whose CLI can resume a session by id. `fork` asks Claude Code for a
/// new session branched off this one (`--fork-session`); other agents ignore it.
pub(crate) fn resume_command(platform: &str, conv_id: &str, source_path: &str, fork: bool) -> Option<(String, String)> {
    let strip = |p: &str| conv_id.strip_prefix(p).map(String::from);
    let (id, cmd) = match platform {
        "claude-code" => {
            let id = strip("cc:")?;
            let fork = if fork { " --fork-session" } else { "" };
            let cmd = format!("claude --resume {}{fork}", shell_word(&id));
            (id, cmd)
        }
        "codex" => {
            let id = strip("codex:")?;
            let cmd = format!("codex resume {}", shell_word(&id));
            (id, cmd)
        }
        "gemini" => {
            let id = strip("gemini:")?;
            let cmd = format!("gemini --resume {}", shell_word(&id));
            (id, cmd)
        }
        "opencode" => {
            let id = strip("opencode:")?;
            let cmd = format!("opencode -s {}", shell_word(&id));
            (id, cmd)
        }
        "copilot" => {
            let id = strip("copilot:")?;
            let cmd = format!("copilot --resume={}", shell_word(&id));
            (id, cmd)
        }
        "qoder" => {
            let id = strip("qoder:")?;
            let bin = if source_path.contains(".qoder-cn") { "qoderclicn" } else { "qodercli" };
            let cmd = format!("{bin} --resume {}", shell_word(&id));
            (id, cmd)
        }
        // Only the CLI's own store can be reopened with `agy --conversation`;
        // desktop-app / IDE conversations live elsewhere.
        "antigravity" if source_path.contains("antigravity-cli") => {
            let id = strip("agy:")?;
            let cmd = format!("agy --conversation={}", shell_word(&id));
            (id, cmd)
        }
        _ => return None,
    };
    Some((id, cmd))
}

// ─── Shared helpers ──────────────────────────────────────────────────────────

fn home(rel: &str) -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(rel))
}

fn ms_to_iso(ms: i64) -> Option<String> {
    (ms > 0)
        .then(|| chrono::DateTime::from_timestamp_millis(ms))
        .flatten()
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn str_of<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

fn non_empty(s: Option<&str>) -> Option<String> {
    s.map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// Copy of an object tool input with some keys renamed (`filePath` →
/// `file_path`, …). A key whose target already exists is left alone.
fn renamed(input: &Value, pairs: &[(&str, &str)]) -> Value {
    let Value::Object(m) = input else { return input.clone() };
    let mut out = Map::new();
    for (k, v) in m {
        let key = pairs
            .iter()
            .find(|(from, to)| from == k && !m.contains_key(*to))
            .map(|(_, to)| *to)
            .unwrap_or(k.as_str());
        out.insert(key.to_string(), v.clone());
    }
    Value::Object(out)
}

/// Arguments arrive either as an object or as a JSON-encoded string.
fn parse_args(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({ "input": s })),
        Some(v) => v.clone(),
        None => Value::Null,
    }
}

/// Human text, or "meta" when the CLI injected it (`<tag>…</tag>` wrappers).
fn user_sender(text: &str) -> &'static str {
    if is_synthetic_local_wrapper(text) {
        "meta"
    } else {
        "human"
    }
}

/// Accumulates one conversation's messages with ids unique to it.
struct Transcript {
    conv_id: String,
    messages: Vec<NormalizedMessage>,
    created_at: Option<String>,
    updated_at: Option<String>,
    usage: TokenUsage,
}

impl Transcript {
    fn new(conv_id: String) -> Self {
        Transcript { conv_id, messages: Vec::new(), created_at: None, updated_at: None, usage: TokenUsage::default() }
    }

    fn push(&mut self, sender: &str, block: Block, ts: &Option<String>, model: Option<String>) {
        let id = format!("{}_{}", self.conv_id, self.messages.len());
        self.messages.push(into_message(id, sender, block, ts, model));
        if let Some(t) = ts {
            if self.created_at.is_none() {
                self.created_at = Some(t.clone());
            }
            self.updated_at = Some(t.clone());
        }
    }

    fn add_usage(&mut self, input: i64, output: i64, cache_read: i64, cache_write: i64) {
        self.usage.input += input.max(0);
        self.usage.output += output.max(0);
        self.usage.cache_read += cache_read.max(0);
        self.usage.cache_write += cache_write.max(0);
    }

    fn first_human(&self) -> Option<&str> {
        self.messages.iter().find(|m| m.sender == "human").map(|m| m.text.as_str())
    }

    fn finish(self, platform: &str, title: Option<String>, cwd: Option<String>, source: &Path) -> Option<NormalizedConversation> {
        if self.messages.is_empty() {
            return None;
        }
        let title = build_title(cwd.as_deref(), title.as_deref().or(self.first_human()));
        let cwd = cwd.unwrap_or_default();
        Some(NormalizedConversation {
            id: self.conv_id,
            platform: platform.to_string(),
            title,
            summary: cwd.clone(),
            cwd,
            source_path: source.to_string_lossy().into_owned(),
            url: String::new(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            messages: self.messages,
            usage: self.usage,
        })
    }
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    let Ok(file) = std::fs::File::open(path) else { return Vec::new() };
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
        .collect()
}

fn open_readonly(path: &Path) -> Option<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    Some(conn)
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> bool {
    conn.prepare(&format!("SELECT {column} FROM {table} LIMIT 0")).is_ok()
}

// ─── OpenCode (~/.local/share/opencode: opencode.db + storage/) ──────────────

fn opencode_dir() -> Option<PathBuf> {
    match std::env::var("XDG_DATA_HOME") {
        Ok(x) if !x.is_empty() => Some(PathBuf::from(x).join("opencode")),
        _ => home(".local/share/opencode"),
    }
}

struct OcSession {
    id: String,
    title: Option<String>,
    directory: Option<String>,
    created: i64,
    updated: i64,
}

/// One OpenCode message: its info object (role, model, tokens, error) and its
/// ordered parts (text / reasoning / tool / …).
struct OcMessage {
    role: String,
    created: i64,
    info: Value,
    parts: Vec<Value>,
}

/// Every session OpenCode keeps under `base`: the SQLite database (1.x writes
/// `session`/`message`/`part`, 2.x `session_v2`/`session_message`) and the
/// older JSON file store. A session present in several wins from the
/// database. `base` may also be the `storage` folder itself.
fn read_opencode_store(base: &Path) -> Vec<NormalizedConversation> {
    let (db, storage) = if base.join("session").is_dir() && !base.join("storage").is_dir() {
        (base.parent().map(|p| p.join("opencode.db")), base.to_path_buf())
    } else {
        (Some(base.join("opencode.db")), base.join("storage"))
    };
    let mut out: Vec<NormalizedConversation> = Vec::new();
    if let Some(db) = db.filter(|p| p.is_file()) {
        out.extend(opencode_sqlite(&db));
    }
    let seen: HashSet<String> = out.iter().map(|c| c.id.clone()).collect();
    out.extend(opencode_json(&storage).into_iter().filter(|c| !seen.contains(&c.id)));
    out
}

fn opencode_sqlite(db: &Path) -> Vec<NormalizedConversation> {
    let Some(conn) = open_readonly(db) else { return Vec::new() };
    let mut v2 = if table_exists(&conn, "session_v2") && table_exists(&conn, "session_message") {
        opencode_sqlite_v2(&conn, db)
    } else {
        Vec::new()
    };
    let v1 = if table_exists(&conn, "session") && table_exists(&conn, "message") {
        opencode_sqlite_v1(&conn, db)
    } else {
        Vec::new()
    };
    // After the 1.x → 2.x migration a session can exist in both layouts; keep
    // whichever copy saw the later activity.
    for c in v1 {
        match v2.iter_mut().find(|x| x.id == c.id) {
            Some(x) if c.updated_at > x.updated_at => *x = c,
            Some(_) => {}
            None => v2.push(c),
        }
    }
    v2
}

fn opencode_sqlite_v1(conn: &Connection, db: &Path) -> Vec<NormalizedConversation> {
    // Sub-agent sessions (`task` tool) carry a parent; their work already
    // shows up in the parent as the task call and its result.
    let parent_filter = if column_exists(conn, "session", "parent_id") { "WHERE parent_id IS NULL" } else { "" };
    let sessions: Vec<OcSession> = conn
        .prepare(&format!(
            "SELECT id, title, directory, time_created, time_updated FROM session {parent_filter} ORDER BY time_created"
        ))
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(OcSession {
                    id: r.get(0)?,
                    title: r.get::<_, Option<String>>(1)?,
                    directory: r.get::<_, Option<String>>(2)?,
                    created: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    updated: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                })
            })?
            .collect()
        })
        .unwrap_or_default();
    let has_parts = table_exists(conn, "part");
    let mut out = Vec::new();
    for s in sessions {
        let mut messages: Vec<(String, OcMessage)> = conn
            .prepare("SELECT id, time_created, data FROM message WHERE session_id = ?1 ORDER BY time_created, id")
            .and_then(|mut st| {
                st.query_map([&s.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(id, ts, data)| {
                let info: Value = serde_json::from_str(&data).ok()?;
                let role = info.get("role").and_then(Value::as_str).unwrap_or("").to_string();
                Some((id, OcMessage { role, created: ts, info, parts: Vec::new() }))
            })
            .collect();
        if has_parts {
            let parts: Vec<(String, String)> = conn
                .prepare("SELECT message_id, data FROM part WHERE session_id = ?1 ORDER BY time_created, id")
                .and_then(|mut st| {
                    st.query_map([&s.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()
                })
                .unwrap_or_default();
            for (mid, data) in parts {
                if let (Some(m), Ok(p)) = (messages.iter_mut().find(|(id, _)| *id == mid), serde_json::from_str(&data)) {
                    m.1.parts.push(p);
                }
            }
        }
        out.extend(opencode_conversation(&s, messages.into_iter().map(|(_, m)| m).collect(), db));
    }
    out
}

fn opencode_sqlite_v2(conn: &Connection, db: &Path) -> Vec<NormalizedConversation> {
    let parent_filter = if column_exists(conn, "session_v2", "parent_id") { "WHERE parent_id IS NULL" } else { "" };
    let sessions: Vec<OcSession> = conn
        .prepare(&format!(
            "SELECT id, title, directory, time_created, time_updated FROM session_v2 {parent_filter} ORDER BY time_created"
        ))
        .and_then(|mut st| {
            st.query_map([], |r| {
                Ok(OcSession {
                    id: r.get(0)?,
                    title: r.get::<_, Option<String>>(1)?,
                    directory: r.get::<_, Option<String>>(2)?,
                    created: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    updated: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                })
            })?
            .collect()
        })
        .unwrap_or_default();
    // 2.4+ moves assistant parts into their own table.
    let has_split = table_exists(conn, "session_part");
    let mut out = Vec::new();
    for s in sessions {
        let rows: Vec<(String, String, i64, String)> = conn
            .prepare("SELECT id, type, time_created, data FROM session_message WHERE session_id = ?1 ORDER BY seq, rowid")
            .and_then(|mut st| {
                st.query_map([&s.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap_or_default();
        let mut messages = Vec::new();
        for (row_id, ty, ts, data) in rows {
            if ty != "user" && ty != "assistant" {
                continue;
            }
            let Ok(info) = serde_json::from_str::<Value>(&data) else { continue };
            let mut parts: Vec<Value> = Vec::new();
            if has_split && ty == "assistant" {
                parts = conn
                    .prepare("SELECT type, data FROM session_part WHERE message_id = ?1 ORDER BY ordinal")
                    .and_then(|mut st| {
                        st.query_map([&row_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|(pty, d)| {
                        let mut p: Value = serde_json::from_str(&d).ok()?;
                        if let Value::Object(m) = &mut p {
                            m.insert("type".into(), Value::String(pty));
                        }
                        Some(p)
                    })
                    .collect();
            }
            match (info.get("text").and_then(Value::as_str), info.get("content")) {
                (Some(t), _) if ty == "user" => parts.push(json!({ "type": "text", "text": t })),
                (_, Some(Value::Array(items))) => parts.extend(items.iter().cloned()),
                (_, Some(Value::String(t))) => parts.push(json!({ "type": "text", "text": t })),
                (Some(t), _) => parts.push(json!({ "type": "text", "text": t })),
                _ => {}
            }
            messages.push(OcMessage { role: ty, created: ts, info, parts });
        }
        out.extend(opencode_conversation(&s, messages, db));
    }
    out
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn json_files(dir: &Path, recursive: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.is_dir() {
            if recursive {
                out.extend(json_files(&p, true));
            }
        } else if p.extension().is_some_and(|e| e == "json") {
            out.push(p);
        }
    }
    out.sort();
    out
}

/// The flat-file store: `session/<project>/<ses>.json`,
/// `message/<ses>/<msg>.json`, `part/<msg>/<part>.json`.
fn opencode_json(storage: &Path) -> Vec<NormalizedConversation> {
    let mut out = Vec::new();
    for file in json_files(&storage.join("session"), true) {
        let Some(v) = read_json(&file) else { continue };
        let Some(id) = v.get("id").and_then(Value::as_str) else { continue };
        if v.get("parentID").is_some_and(|p| !p.is_null()) {
            continue;
        }
        let s = OcSession {
            id: id.to_string(),
            title: v.get("title").and_then(Value::as_str).map(String::from),
            directory: v.get("directory").and_then(Value::as_str).map(String::from),
            created: v.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0),
            updated: v.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(0),
        };
        let mut messages: Vec<OcMessage> = json_files(&storage.join("message").join(id), false)
            .iter()
            .filter_map(|p| {
                let info = read_json(p)?;
                let mid = info.get("id").and_then(Value::as_str)?.to_string();
                let parts = json_files(&storage.join("part").join(&mid), false).iter().filter_map(|p| read_json(p)).collect();
                Some(OcMessage {
                    role: info.get("role").and_then(Value::as_str).unwrap_or("").to_string(),
                    created: info.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0),
                    info,
                    parts,
                })
            })
            .collect();
        messages.sort_by(|a, b| {
            (a.created, a.info.get("id").and_then(Value::as_str)).cmp(&(b.created, b.info.get("id").and_then(Value::as_str)))
        });
        out.extend(opencode_conversation(&s, messages, &file));
    }
    out
}

/// OpenCode's tools under the reader's names.
fn opencode_tool(name: &str, input: &Value) -> (String, Value) {
    const KEYS: &[(&str, &str)] = &[
        ("filePath", "file_path"),
        ("oldString", "old_string"),
        ("newString", "new_string"),
        ("replaceAll", "replace_all"),
    ];
    let input = renamed(input, KEYS);
    let to = |n: &str| (n.to_string(), input.clone());
    match name {
        "bash" => to("Bash"),
        "read" => to("Read"),
        "write" => to("Write"),
        "edit" => to("Edit"),
        "multiedit" => {
            let mut v = input.clone();
            if let Some(edits) = input.get("edits").and_then(Value::as_array) {
                v["edits"] = Value::Array(edits.iter().map(|e| renamed(e, KEYS)).collect());
            }
            ("MultiEdit".into(), v)
        }
        "patch" | "apply_patch" => {
            let patch = str_of(&input, &["patchText", "patch", "input"]).unwrap_or("");
            ("Patch".into(), json!({ "patch": patch }))
        }
        "grep" => to("Grep"),
        "glob" => to("Glob"),
        "webfetch" => to("WebFetch"),
        "websearch" => to("WebSearch"),
        "task" => to("Task"),
        "todowrite" => to("TodoWrite"),
        _ => (name.to_string(), input),
    }
}

fn opencode_conversation(s: &OcSession, messages: Vec<OcMessage>, source: &Path) -> Option<NormalizedConversation> {
    let mut t = Transcript::new(format!("opencode:{}", s.id));
    for m in messages {
        let ts = ms_to_iso(m.created);
        let model = non_empty(str_of(&m.info, &["modelID", "modelId"]));
        if m.role == "assistant" {
            let tk = |p: &str| m.info.get("tokens").and_then(|t| t.pointer(p)).and_then(Value::as_i64).unwrap_or(0);
            t.add_usage(tk("/input"), tk("/output") + tk("/reasoning"), tk("/cache/read"), tk("/cache/write"));
        }
        for part in &m.parts {
            let ty = part.get("type").and_then(Value::as_str).unwrap_or("");
            match ty {
                "text" => {
                    // `synthetic` text is OpenCode's own (attachment summaries).
                    if part.get("synthetic").and_then(Value::as_bool) == Some(true)
                        || part.get("ignored").and_then(Value::as_bool) == Some(true)
                    {
                        continue;
                    }
                    let text = part.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if text.is_empty() {
                        continue;
                    }
                    if m.role == "user" {
                        t.push(user_sender(text), Block::text("text", text), &ts, None);
                    } else {
                        t.push("assistant", Block::text("text", text), &ts, model.clone());
                    }
                }
                "reasoning" => {
                    let text = part.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if !text.is_empty() {
                        t.push("assistant", Block::text("thinking", text), &ts, model.clone());
                    }
                }
                "tool" => {
                    let name = str_of(part, &["tool", "name"]).unwrap_or("tool");
                    let call_id = str_of(part, &["callID", "id"]);
                    let state = part.get("state");
                    let raw = state.and_then(|s| s.get("input")).or_else(|| part.get("input")).cloned().unwrap_or(Value::Null);
                    let (tool, input) = opencode_tool(name, &raw);
                    t.push("assistant", tool_use_block(&tool, &input, call_id), &ts, model.clone());
                    let status = state.and_then(|s| s.get("status")).and_then(Value::as_str).unwrap_or("");
                    let output = state.and_then(|s| s.get("output")).and_then(Value::as_str);
                    let error = state.and_then(|s| s.get("error")).and_then(Value::as_str);
                    match status {
                        "completed" => t.push(
                            "assistant",
                            tool_result_block(output.unwrap_or(""), call_id, false, Vec::new()),
                            &ts,
                            model.clone(),
                        ),
                        "error" => t.push(
                            "assistant",
                            tool_result_block(error.or(output).unwrap_or(""), call_id, true, Vec::new()),
                            &ts,
                            model.clone(),
                        ),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if let Some(err) = m.info.get("error") {
            let name = err.get("name").and_then(Value::as_str).unwrap_or("");
            if name == "MessageAbortedError" {
                t.push("meta", Block::event("[Request interrupted by user]", "interrupted"), &ts, None);
            } else {
                let text = err.pointer("/data/message").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(name);
                if !text.is_empty() {
                    t.push("meta", Block::text("text", format!("Error: {text}")), &ts, None);
                }
            }
        }
    }
    if t.created_at.is_none() {
        t.created_at = ms_to_iso(s.created);
    }
    if let Some(u) = ms_to_iso(s.updated) {
        if t.updated_at.as_ref().is_none_or(|x| *x < u) {
            t.updated_at = Some(u);
        }
    }
    // OpenCode's placeholder title for a new session is "New session - <date>".
    let title = non_empty(s.title.as_deref()).filter(|x| !x.starts_with("New session - ") && !x.starts_with("Child session - "));
    t.finish("opencode", title, non_empty(s.directory.as_deref()), source)
}

// ─── Gemini CLI (~/.gemini/tmp/<hash>/chats/session-*.json[l]) ──────────────

fn gemini_dir() -> Option<PathBuf> {
    home(".gemini/tmp")
}

/// A session file as the single `{sessionId, …, messages: [...]}` object the
/// old `.json` format stores. The `.jsonl` format is replayed the way Gemini
/// CLI loads it: a line with `sessionId` is metadata, a line with `id` is a
/// message (a later line with the same id replaces it in place), `$set`
/// merges metadata (its `messages` replace the list) and `$rewindTo` drops a
/// message and everything after it.
fn gemini_document(data: &str) -> Option<Value> {
    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(data) {
        map.entry("messages").or_insert_with(|| Value::Array(Vec::new()));
        return Some(Value::Object(map));
    }
    let mut meta = Map::new();
    let mut messages: Vec<Value> = Vec::new();
    fn upsert(list: &mut Vec<Value>, msg: Value) {
        let Some(id) = msg.get("id").and_then(Value::as_str).map(String::from) else { return };
        match list.iter().position(|m| m.get("id").and_then(Value::as_str) == Some(&id)) {
            Some(i) => list[i] = msg,
            None => list.push(msg),
        }
    }
    let mut seen = false;
    for line in data.lines() {
        let Ok(Value::Object(mut rec)) = serde_json::from_str::<Value>(line) else { continue };
        seen = true;
        if let Some(id) = rec.get("$rewindTo").and_then(Value::as_str) {
            let keep = messages.iter().position(|m| m.get("id").and_then(Value::as_str) == Some(id)).unwrap_or(0);
            messages.truncate(keep);
        } else if rec.get("id").is_some_and(Value::is_string) {
            upsert(&mut messages, Value::Object(rec));
        } else if let Some(Value::Object(mut set)) = rec.remove("$set") {
            if let Some(Value::Array(list)) = set.remove("messages") {
                messages.clear();
                for m in list {
                    upsert(&mut messages, m);
                }
            }
            meta.extend(set);
        } else if rec.get("sessionId").is_some_and(Value::is_string) {
            if let Some(Value::Array(list)) = rec.remove("messages") {
                for m in list {
                    upsert(&mut messages, m);
                }
            }
            meta.extend(rec);
        }
    }
    if !seen {
        return None;
    }
    meta.insert("messages".into(), Value::Array(messages));
    Some(Value::Object(meta))
}

fn gemini_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items.iter().filter_map(|i| i.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn gemini_tool(name: &str, args: &Value) -> (String, Value) {
    let input = renamed(args, &[("absolute_path", "file_path"), ("dir_path", "path")]);
    let to = |n: &str| (n.to_string(), input.clone());
    match name {
        "run_shell_command" => to("Bash"),
        "read_file" => to("Read"),
        "write_file" => to("Write"),
        "replace" | "edit" => to("Edit"),
        "glob" => to("Glob"),
        "search_file_content" | "grep_search" | "grep" => to("Grep"),
        "google_web_search" | "web_search" => to("WebSearch"),
        "web_fetch" => {
            // web_fetch takes a free-form prompt with the URLs inside it.
            let mut v = input.clone();
            if v.get("url").is_none() {
                let prompt = str_of(&input, &["prompt"]).unwrap_or("");
                if let Some(url) = prompt.split_whitespace().find(|w| w.starts_with("http://") || w.starts_with("https://")) {
                    v["url"] = Value::String(url.to_string());
                }
            }
            ("WebFetch".into(), v)
        }
        "write_todos" => to("TodoWrite"),
        _ => (name.to_string(), args.clone()),
    }
}

/// Output of a Gemini tool call: `resultDisplay` (a string, or a FileDiff with
/// the patch), else the function response's `output` / `error`.
fn gemini_tool_output(call: &Value) -> String {
    match call.get("resultDisplay") {
        Some(Value::String(s)) if !s.is_empty() => return s.clone(),
        Some(d @ Value::Object(_)) => {
            if let Some(diff) = d.get("fileDiff").and_then(Value::as_str) {
                return diff.to_string();
            }
        }
        _ => {}
    }
    for item in call.get("result").and_then(Value::as_array).into_iter().flatten() {
        for key in ["output", "error"] {
            if let Some(t) = item.pointer(&format!("/functionResponse/response/{key}")).and_then(Value::as_str) {
                return t.to_string();
            }
        }
    }
    match call.get("result") {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn parse_gemini_session(path: &Path) -> Option<NormalizedConversation> {
    let name = path.file_name()?.to_str()?;
    if !name.starts_with("session-") || path.parent()?.file_name()? != "chats" {
        return None;
    }
    // `--resume` migrates an old `.json` to `.jsonl` and leaves the original.
    if path.extension()? == "json" && path.with_extension("jsonl").exists() {
        return None;
    }
    let doc = gemini_document(&std::fs::read_to_string(path).ok()?)?;
    let session_id = doc.get("sessionId").and_then(Value::as_str)?.to_string();
    let cwd = std::fs::read_to_string(path.parent()?.parent()?.join(".project_root"))
        .ok()
        .and_then(|s| non_empty(Some(&s)));

    let mut t = Transcript::new(format!("gemini:{session_id}"));
    for msg in doc.get("messages").and_then(Value::as_array).into_iter().flatten() {
        let ts = msg.get("timestamp").and_then(Value::as_str).map(String::from);
        match msg.get("type").and_then(Value::as_str).unwrap_or("") {
            "user" => {
                let text = gemini_text(msg.get("content"));
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                if text.starts_with('/') && !text.contains('\n') {
                    t.push("meta", Block::event(text, "command"), &ts, None);
                } else if text.starts_with("<session_context>") || text.starts_with("<hook_context>") {
                    t.push("meta", Block::text("text", text), &ts, None);
                } else {
                    t.push(user_sender(text), Block::text("text", text), &ts, None);
                }
            }
            "gemini" => {
                let model = non_empty(msg.get("model").and_then(Value::as_str));
                if let Some(tk) = msg.get("tokens") {
                    let n = |k: &str| tk.get(k).and_then(Value::as_i64).unwrap_or(0);
                    // `input` is the whole prompt, cached part included.
                    t.add_usage(n("input") - n("cached"), n("output") + n("thoughts"), n("cached"), 0);
                }
                let thoughts: Vec<String> = msg
                    .get("thoughts")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|th| {
                        let subject = th.get("subject").and_then(Value::as_str).unwrap_or("").trim();
                        let desc = th.get("description").and_then(Value::as_str).unwrap_or("").trim();
                        match (subject.is_empty(), desc.is_empty()) {
                            (false, false) => Some(format!("**{subject}**\n\n{desc}")),
                            (false, true) => Some(format!("**{subject}**")),
                            (true, false) => Some(desc.to_string()),
                            _ => None,
                        }
                    })
                    .collect();
                if !thoughts.is_empty() {
                    t.push("assistant", Block::text("thinking", thoughts.join("\n\n")), &ts, model.clone());
                }
                let text = gemini_text(msg.get("content"));
                if !text.trim().is_empty() {
                    t.push("assistant", Block::text("text", text.trim()), &ts, model.clone());
                }
                for call in msg.get("toolCalls").and_then(Value::as_array).into_iter().flatten() {
                    let Some(name) = call.get("name").and_then(Value::as_str) else { continue };
                    let id = call.get("id").and_then(Value::as_str);
                    let (tool, input) = gemini_tool(name, call.get("args").unwrap_or(&Value::Null));
                    t.push("assistant", tool_use_block(&tool, &input, id), &ts, model.clone());
                    let status = call.get("status").and_then(Value::as_str).unwrap_or("");
                    if matches!(status, "executing" | "scheduled" | "validating" | "awaiting_approval") {
                        continue;
                    }
                    let mut output = gemini_tool_output(call);
                    if output.is_empty() && matches!(status, "cancelled" | "canceled") {
                        output = "[cancelled]".into();
                    }
                    let failed = status == "error";
                    t.push("assistant", tool_result_block(&output, id, failed, Vec::new()), &ts, model.clone());
                }
            }
            "error" | "warning" => {
                let text = gemini_text(msg.get("content"));
                if !text.trim().is_empty() {
                    t.push("meta", Block::text("text", text.trim()), &ts, None);
                }
            }
            _ => {}
        }
    }
    let title = non_empty(doc.get("summary").and_then(Value::as_str));
    t.finish("gemini", title, cwd, path)
}

// ─── GitHub Copilot CLI (~/.copilot/session-state/<id>/events.jsonl) ────────

fn copilot_dir() -> Option<PathBuf> {
    match std::env::var("COPILOT_HOME") {
        Ok(x) if !x.is_empty() => Some(PathBuf::from(x).join("session-state")),
        _ => home(".copilot/session-state"),
    }
}

/// Top-level `key: value` pairs of `workspace.yaml` — all that is read from it
/// (id, cwd, name, summary), so no YAML parser is needed.
fn simple_yaml(text: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for line in text.lines() {
        if line.starts_with([' ', '\t', '-', '#']) {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
                .unwrap_or(v);
            if !v.is_empty() && v != "|" && v != ">" {
                out.insert(k.trim().to_string(), v.to_string());
            }
        }
    }
    out
}

fn copilot_tool(name: &str, args: &Value) -> (String, Value) {
    let input = renamed(args, &[("path", "file_path"), ("old_str", "old_string"), ("new_str", "new_string"), ("file_text", "content")]);
    let to = |n: &str| (n.to_string(), input.clone());
    match name {
        "bash" | "shell" | "powershell" => ("Bash".into(), args.clone()),
        "view" | "read" => to("Read"),
        "create" => to("Write"),
        "edit" | "str_replace" => to("Edit"),
        "str_replace_editor" => match args.get("command").and_then(Value::as_str) {
            Some("view") => to("Read"),
            Some("create") => to("Write"),
            Some("str_replace") => to("Edit"),
            _ => (name.to_string(), args.clone()),
        },
        "grep" | "rg" => ("Grep".into(), args.clone()),
        "glob" => ("Glob".into(), args.clone()),
        "web_fetch" => ("WebFetch".into(), args.clone()),
        "web_search" => ("WebSearch".into(), args.clone()),
        "task" => ("Task".into(), args.clone()),
        _ => (name.to_string(), args.clone()),
    }
}

fn copilot_result_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.as_str().or_else(|| i.get("text").and_then(Value::as_str)))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn parse_copilot_session(path: &Path) -> Option<NormalizedConversation> {
    if path.file_name()? != "events.jsonl" {
        return None;
    }
    let dir = path.parent()?;
    let ws = std::fs::read_to_string(dir.join("workspace.yaml")).map(|t| simple_yaml(&t)).unwrap_or_default();
    let mut session_id = ws.get("id").cloned();
    let mut cwd = ws.get("cwd").cloned();
    let events = read_jsonl(path);
    for e in &events {
        if e.get("type").and_then(Value::as_str) == Some("session.start") {
            let d = &e["data"];
            session_id = session_id.or_else(|| d.get("sessionId").and_then(Value::as_str).map(String::from));
            cwd = cwd.or_else(|| d.pointer("/context/cwd").and_then(Value::as_str).map(String::from));
        }
    }
    let session_id = session_id.or_else(|| dir.file_name()?.to_str().map(String::from))?;

    let mut t = Transcript::new(format!("copilot:{session_id}"));
    let mut model: Option<String> = None;
    let mut saw_usage_records = false;
    let mut reply_output = 0i64;
    // report_intent calls are UI labels, not work; their results are dropped too.
    let mut intents: HashSet<String> = HashSet::new();
    for e in &events {
        let d = &e["data"];
        // Messages inside a sub-agent belong to its task call, not the session.
        if d.get("parentToolCallId").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let ts = e.get("timestamp").and_then(Value::as_str).map(String::from);
        match e.get("type").and_then(Value::as_str).unwrap_or("") {
            "session.model_change" => {
                model = non_empty(str_of(d, &["newModel", "model"])).or(model);
            }
            "session.usage_record" => {
                saw_usage_records = true;
                let u = &d["usage"];
                let n = |k: &str| u.get(k).and_then(Value::as_i64).unwrap_or(0);
                // `inputTokens` includes cache hits.
                t.add_usage(n("inputTokens") - n("cacheReadTokens"), n("outputTokens"), n("cacheReadTokens"), n("cacheWriteTokens"));
                if let Some(m) = non_empty(u.get("model").and_then(Value::as_str)) {
                    model = Some(m);
                }
            }
            "user.message" => {
                let text = d.get("content").and_then(Value::as_str).unwrap_or("").trim();
                if !text.is_empty() {
                    t.push(user_sender(text), Block::text("text", text), &ts, None);
                }
            }
            "assistant.message" => {
                if let Some(m) = non_empty(d.get("model").and_then(Value::as_str)) {
                    model = Some(m);
                }
                reply_output += d.get("outputTokens").and_then(Value::as_i64).unwrap_or(0);
                if let Some(r) = non_empty(d.get("reasoningText").and_then(Value::as_str)) {
                    t.push("assistant", Block::text("thinking", r), &ts, model.clone());
                }
                if let Some(c) = non_empty(d.get("content").and_then(Value::as_str)) {
                    t.push("assistant", Block::text("text", c), &ts, model.clone());
                }
                for call in d.get("toolRequests").and_then(Value::as_array).into_iter().flatten() {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let id = call.get("toolCallId").and_then(Value::as_str);
                    if name == "report_intent" {
                        intents.extend(id.map(String::from));
                        continue;
                    }
                    let (tool, input) = copilot_tool(name, &parse_args(call.get("arguments")));
                    t.push("assistant", tool_use_block(&tool, &input, id), &ts, model.clone());
                }
            }
            "tool.execution_complete" => {
                let id = d.get("toolCallId").and_then(Value::as_str);
                if id.is_some_and(|i| intents.contains(i)) {
                    continue;
                }
                let ok = d.get("success").and_then(Value::as_bool).unwrap_or(true);
                let text = if ok {
                    copilot_result_text(d.pointer("/result/content"))
                } else {
                    copilot_result_text(d.pointer("/error/message"))
                };
                t.push("assistant", tool_result_block(&text, id, !ok, Vec::new()), &ts, model.clone());
            }
            "session.compaction_complete" => {
                if let Some(s) = non_empty(d.get("summaryContent").and_then(Value::as_str)) {
                    t.push("meta", Block::event(s, "compact"), &ts, None);
                }
            }
            "abort" => t.push("meta", Block::event("[Request interrupted by user]", "interrupted"), &ts, None),
            _ => {}
        }
    }
    if !saw_usage_records {
        t.add_usage(0, reply_output, 0, 0);
    }
    let title = ws.get("name").or(ws.get("summary")).cloned();
    t.finish("copilot", title, cwd, path)
}

// ─── Qoder (~/.qoder/projects/**/<session>.jsonl — Claude Code's schema) ────

fn qoder_dir() -> Option<PathBuf> {
    match std::env::var("QODER_CONFIG_DIR") {
        Ok(x) if !x.is_empty() => Some(PathBuf::from(x).join("projects")),
        _ => home(".qoder/projects"),
    }
}

/// The China edition (`qoderclicn`) keeps its own data directory.
fn qoder_extra_dirs(dir: &Path) -> Vec<PathBuf> {
    if qoder_dir().as_deref() != Some(dir) {
        return Vec::new();
    }
    match std::env::var("QODERCN_CONFIG_DIR") {
        Ok(x) if !x.is_empty() => vec![PathBuf::from(x).join("projects")],
        _ => home(".qoder-cn/projects").into_iter().collect(),
    }
}

fn parse_qoder_session(path: &Path) -> Option<NormalizedConversation> {
    let mut conv = parse_claude_code_session(path)?;
    let sid = conv.id.strip_prefix("cc:").unwrap_or(&conv.id).to_string();
    conv.id = format!("qoder:{sid}");
    conv.platform = "qoder".into();
    // Message ids are global keys; keep them apart from Claude Code's.
    for m in &mut conv.messages {
        m.id = format!("qoder:{}", m.id);
    }
    Some(conv)
}

// ─── Antigravity (~/.gemini/antigravity-cli/brain/<id>/…/transcript_full.jsonl)

fn antigravity_dir() -> Option<PathBuf> {
    home(".gemini/antigravity-cli/brain")
}

/// The desktop app and the IDE write the same layout beside the CLI's.
fn antigravity_extra_dirs(dir: &Path) -> Vec<PathBuf> {
    let Some(gemini) = dir.parent().and_then(Path::parent) else { return Vec::new() };
    if dir.parent().and_then(|p| p.file_name()) != Some(std::ffi::OsStr::new("antigravity-cli")) {
        return Vec::new();
    }
    ["antigravity", "antigravity-ide", "antigravity-acp"]
        .iter()
        .map(|n| gemini.join(n).join("brain"))
        .collect()
}

struct AgySummary {
    title: Option<String>,
    cwd: Option<String>,
    subagent: bool,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Title, project folder and sub-agent flag from agy's own index
/// (`<app dir>/conversation_summaries.db`), read-only.
fn agy_summary(brain: &Path, id: &str) -> Option<AgySummary> {
    let db = brain.parent()?.join("conversation_summaries.db");
    if !db.is_file() {
        return None;
    }
    let conn = open_readonly(&db)?;
    let sql_full = "SELECT title, workspace_uris, nesting_depth, agent_name FROM conversation_summaries WHERE conversation_id = ?1";
    let sql_min = "SELECT title, workspace_uris, 0, '' FROM conversation_summaries WHERE conversation_id = ?1";
    let row = conn
        .query_row(sql_full, [id], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?))
        })
        .or_else(|_| {
            conn.query_row(sql_min, [id], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?))
            })
        })
        .ok()?;
    let cwd = row
        .1
        .and_then(|u| serde_json::from_str::<Vec<String>>(&u).ok())
        .and_then(|v| v.into_iter().next())
        .and_then(|u| u.strip_prefix("file://").map(percent_decode))
        .filter(|p| !p.is_empty());
    Some(AgySummary {
        title: non_empty(row.0.as_deref()),
        cwd,
        subagent: row.2.unwrap_or(0) > 0 || row.3.is_some_and(|a| !a.is_empty()),
    })
}

/// agy wraps each prompt in `<USER_REQUEST>` and appends its own context
/// (`<ADDITIONAL_METADATA>`, `<USER_SETTINGS_CHANGE>`, …).
fn agy_user_request(content: &str) -> &str {
    content
        .split_once("<USER_REQUEST>")
        .and_then(|(_, rest)| rest.split_once("</USER_REQUEST>"))
        .map(|(inner, _)| inner.trim())
        .unwrap_or_else(|| content.trim())
}

/// `changed setting `Model Selection` from X to Y.` → Y.
fn agy_model_change(content: &str) -> Option<String> {
    let rest = &content[content.find("Model Selection")?..];
    let tail = &rest[rest.find(" to ")? + 4..];
    let end = tail.find(". ").or_else(|| tail.find('\n')).unwrap_or(tail.len());
    let m = tail[..end].trim().trim_end_matches('.').trim();
    (!m.is_empty() && !m.eq_ignore_ascii_case("none")).then(|| m.to_string())
}

fn agy_strip_system(raw: &str) -> &str {
    let mut s = raw.trim();
    if s.starts_with("The following is a <SYSTEM_MESSAGE>") {
        s = s.split_once('\n').map(|(_, r)| r.trim()).unwrap_or(s);
    }
    if let Some(after) = s.strip_prefix("<SYSTEM_MESSAGE") {
        if let Some((_, body)) = after.split_once('>') {
            s = body.strip_suffix("</SYSTEM_MESSAGE>").unwrap_or(body).trim();
        }
    }
    s
}

fn agy_tool(name: &str, args: &Value) -> (String, Value) {
    let path = str_of(args, &["AbsolutePath", "TargetFile", "File", "Path", "file_path", "path"]).unwrap_or("");
    let mut out = match args {
        Value::Object(m) => m.clone(),
        _ => Map::new(),
    };
    let mut set = |k: &str, v: Value| {
        out.insert(k.to_string(), v);
    };
    let s = |keys: &[&str]| Value::String(str_of(args, keys).unwrap_or("").to_string());
    let tool = match name {
        "run_command" | "run_shell_command" => {
            set("command", s(&["CommandLine", "command", "cmd"]));
            if let Some(d) = str_of(args, &["toolSummary"]) {
                set("description", Value::String(d.to_string()));
            }
            "Bash"
        }
        "view_file" | "read_file" => {
            set("file_path", Value::String(path.into()));
            "Read"
        }
        "write_to_file" | "write_file" => {
            set("file_path", Value::String(path.into()));
            set("content", s(&["CodeContent", "Content", "content"]));
            "Write"
        }
        "replace_file_content" | "edit_file" | "multi_replace_file_content" => {
            set("file_path", Value::String(path.into()));
            match args.get("ReplacementChunks").and_then(Value::as_array) {
                Some(chunks) => {
                    let edits: Vec<Value> = chunks
                        .iter()
                        .map(|c| {
                            json!({
                                "old_string": str_of(c, &["TargetContent", "Target", "old_string"]).unwrap_or(""),
                                "new_string": str_of(c, &["ReplacementContent", "Replacement", "new_string"]).unwrap_or(""),
                            })
                        })
                        .collect();
                    set("edits", Value::Array(edits));
                    "MultiEdit"
                }
                None => {
                    set("old_string", s(&["TargetContent", "Target", "old_string"]));
                    set("new_string", s(&["ReplacementContent", "Replacement", "new_string"]));
                    "Edit"
                }
            }
        }
        "grep_search" => {
            set("pattern", s(&["Query", "Pattern", "query", "pattern"]));
            if let Some(p) = str_of(args, &["SearchPath", "SearchDirectory", "path"]) {
                set("path", Value::String(p.into()));
            }
            "Grep"
        }
        "find_by_name" => {
            set("pattern", s(&["Pattern", "pattern", "Query"]));
            if let Some(p) = str_of(args, &["SearchDirectory", "SearchPath", "path"]) {
                set("path", Value::String(p.into()));
            }
            "Glob"
        }
        "search_web" => {
            set("query", s(&["query", "Query"]));
            "WebSearch"
        }
        "read_url_content" => {
            set("url", s(&["Url", "url"]));
            "WebFetch"
        }
        _ => return (name.to_string(), args.clone()),
    };
    (tool.to_string(), Value::Object(out))
}

/// Exit status of a shell step, from the header agy writes before the output.
fn agy_exit_code(output: &str) -> Option<i64> {
    for line in output.lines().take(12).map(str::trim) {
        if matches!(line, "Output:" | "Command Output:" | "Command output:") {
            break;
        }
        if let Some(c) = line.strip_prefix("The command failed with exit code:") {
            return c.trim().parse().ok();
        }
        if let Some(c) = line.strip_prefix("Command exited with code ") {
            return c.trim().trim_end_matches('.').parse().ok();
        }
        if line == "The command completed successfully." {
            return Some(0);
        }
    }
    None
}

/// Drop the `Created At:` / `Completed At:` lines agy puts before every result.
fn agy_result_body(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let skip = lines
        .iter()
        .take_while(|l| l.starts_with("Created At:") || l.starts_with("Completed At:"))
        .count();
    lines[skip..].join("\n")
}

fn parse_antigravity_session(path: &Path) -> Option<NormalizedConversation> {
    if path.file_name()? != "transcript_full.jsonl" {
        return None;
    }
    // <brain>/<id>/.system_generated/logs/transcript_full.jsonl
    let conv_dir = path.parent()?.parent()?.parent()?;
    let id = conv_dir.file_name()?.to_str()?.to_string();
    let brain = conv_dir.parent()?;
    let summary = agy_summary(brain, &id);
    if summary.as_ref().is_some_and(|s| s.subagent) {
        return None;
    }

    let mut t = Transcript::new(format!("agy:{id}"));
    let mut pending: VecDeque<(String, String)> = VecDeque::new();
    let mut current_model: Option<String> = None;
    for (idx, step) in read_jsonl(path).into_iter().enumerate() {
        let ts = step.get("created_at").and_then(Value::as_str).map(String::from);
        let ty = step.get("type").and_then(Value::as_str).unwrap_or("");
        let source = step.get("source").and_then(Value::as_str).unwrap_or("");
        let content = step.get("content").and_then(Value::as_str).unwrap_or("");
        let error = step.get("error").and_then(Value::as_str).unwrap_or("");
        let status = step.get("status").and_then(Value::as_str).unwrap_or("");
        match ty {
            "USER_INPUT" => {
                pending.clear();
                if let Some(m) = agy_model_change(content) {
                    current_model = Some(m);
                }
                let text = agy_user_request(content);
                if !text.is_empty() {
                    t.push(user_sender(text), Block::text("text", text), &ts, None);
                }
            }
            "GENERIC" => {
                let (call_id, raw_name) = pending.pop_front().unzip();
                let output = if content.trim().is_empty() { error } else { content };
                let shell = raw_name.as_deref().is_some_and(|n| matches!(n, "run_command" | "run_shell_command"));
                let failed = matches!(status, "ERROR" | "INVALID")
                    || !error.is_empty()
                    || (shell && agy_exit_code(output).is_some_and(|c| c != 0));
                let body = agy_result_body(output);
                t.push("assistant", tool_result_block(&body, call_id.as_deref(), failed, Vec::new()), &ts, current_model.clone());
            }
            "ERROR_MESSAGE" if !pending.is_empty() => {
                let (call_id, _) = pending.pop_front().unzip();
                let text = if error.is_empty() { content } else { error };
                t.push("assistant", tool_result_block(text, call_id.as_deref(), true, Vec::new()), &ts, current_model.clone());
            }
            "PLANNER_RESPONSE" => {
                pending.clear();
                // Steps report the model id; one without inherits the last one
                // seen, or the name from the latest settings change.
                if let Some(m) = non_empty(step.get("model").and_then(Value::as_str)) {
                    current_model = Some(m);
                }
                let model = current_model.clone();
                let n = |k: &str| step.get(k).and_then(Value::as_i64).unwrap_or(0);
                t.add_usage(n("input_tokens"), n("output_tokens"), n("cache_read_tokens"), 0);
                if let Some(th) = non_empty(step.get("thinking").and_then(Value::as_str)) {
                    t.push("assistant", Block::text("thinking", th), &ts, model.clone());
                }
                if !content.trim().is_empty() {
                    t.push("assistant", Block::text("text", content.trim()), &ts, model.clone());
                }
                for (j, call) in step.get("tool_calls").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    let raw = call.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let call_id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .unwrap_or_else(|| format!("step-{idx}-call-{j}"));
                    let (tool, input) = agy_tool(raw, call.get("args").unwrap_or(&Value::Null));
                    t.push("assistant", tool_use_block(&tool, &input, Some(&call_id)), &ts, model.clone());
                    pending.push_back((call_id, raw.to_string()));
                }
            }
            "SYSTEM_MESSAGE" => {
                let inner = agy_strip_system(content);
                if !inner.is_empty() {
                    t.push("meta", Block::text("text", inner), &ts, None);
                }
            }
            "ERROR_MESSAGE" => {
                let text = if error.trim().is_empty() { content } else { error };
                if !text.trim().is_empty() {
                    t.push("meta", Block::text("text", format!("Error: {}", text.trim())), &ts, None);
                }
            }
            "CHECKPOINT" => {
                if !content.trim().is_empty() {
                    t.push("meta", Block::event(content.trim(), "compact"), &ts, None);
                }
            }
            _ if source == "MODEL" && !content.trim().is_empty() => {
                t.push("assistant", Block::text("text", content.trim()), &ts, current_model.clone());
            }
            _ => {}
        }
    }
    let (title, cwd) = summary.map(|s| (s.title, s.cwd)).unwrap_or((None, None));
    t.finish("antigravity", title, cwd, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cf_more_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn write_lines(path: &Path, lines: &[Value]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
    }

    fn shape(c: &NormalizedConversation) -> Vec<(&str, &str)> {
        c.messages.iter().map(|m| (m.sender.as_str(), m.kind.as_str())).collect()
    }

    fn meta(m: &NormalizedMessage) -> Value {
        serde_json::from_str(m.meta.as_deref().unwrap_or("{}")).unwrap()
    }

    #[test]
    fn resume_commands_per_platform() {
        let r = |p: &str, id: &str, src: &str, fork: bool| resume_command(p, id, src, fork).map(|x| x.1);
        assert_eq!(r("claude-code", "cc:abc", "", false).as_deref(), Some("claude --resume abc"));
        assert_eq!(r("claude-code", "cc:abc", "", true).as_deref(), Some("claude --resume abc --fork-session"));
        assert_eq!(r("codex", "codex:x", "", true).as_deref(), Some("codex resume x"));
        assert_eq!(r("gemini", "gemini:g-1", "", false).as_deref(), Some("gemini --resume g-1"));
        assert_eq!(r("opencode", "opencode:ses_1", "", false).as_deref(), Some("opencode -s ses_1"));
        assert_eq!(r("copilot", "copilot:c1", "", false).as_deref(), Some("copilot --resume=c1"));
        assert_eq!(r("qoder", "qoder:q", "/u/.qoder/projects/p/q.jsonl", false).as_deref(), Some("qodercli --resume q"));
        assert_eq!(r("qoder", "qoder:q", "/u/.qoder-cn/projects/p/q.jsonl", false).as_deref(), Some("qoderclicn --resume q"));
        assert_eq!(
            r("antigravity", "agy:a", "/u/.gemini/antigravity-cli/brain/a/.system_generated/logs/transcript_full.jsonl", false).as_deref(),
            Some("agy --conversation=a")
        );
        assert_eq!(r("antigravity", "agy:a", "/u/.gemini/antigravity/brain/a/x.jsonl", false), None);
        assert_eq!(r("pi", "pi:x", "", false), None);
        assert_eq!(r("claude-code", "cc:a b", "", false).as_deref(), Some("claude --resume 'a b'"));
    }

    fn opencode_v1_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, title TEXT NOT NULL, directory TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE part (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, message_id TEXT NOT NULL, time_created INTEGER NOT NULL, data TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute("INSERT INTO session VALUES ('ses_1', NULL, 'Fix the build', '/work/proj', 1790000000000, 1790000009000)", []).unwrap();
        conn.execute("INSERT INTO session VALUES ('ses_sub', 'ses_1', 'sub', '/work/proj', 1790000000000, 1790000009000)", []).unwrap();
        let msg = |id: &str, sid: &str, ts: i64, data: Value| {
            conn.execute("INSERT INTO message VALUES (?1, ?2, ?3, ?4)", rusqlite::params![id, sid, ts, data.to_string()]).unwrap();
        };
        let part = |id: &str, mid: &str, ts: i64, data: Value| {
            conn.execute("INSERT INTO part VALUES (?1, 'ses_1', ?2, ?3, ?4)", rusqlite::params![id, mid, ts, data.to_string()]).unwrap();
        };
        msg("msg_1", "ses_1", 1790000001000, json!({"role":"user"}));
        part("prt_1", "msg_1", 1790000001000, json!({"type":"text","text":"build is broken"}));
        part("prt_2", "msg_1", 1790000001001, json!({"type":"text","text":"Called the Read tool","synthetic":true}));
        msg("msg_2", "ses_1", 1790000002000, json!({"role":"assistant","modelID":"glm-5","providerID":"zai","tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":50,"write":0}}}));
        part("prt_3", "msg_2", 1790000002000, json!({"type":"reasoning","text":"check it"}));
        part("prt_4", "msg_2", 1790000002001, json!({"type":"tool","tool":"edit","callID":"call_1","state":{"status":"completed","input":{"filePath":"/work/proj/a.rs","oldString":"a","newString":"b"},"output":"ok"}}));
        part("prt_5", "msg_2", 1790000002002, json!({"type":"tool","tool":"bash","callID":"call_2","state":{"status":"error","input":{"command":"cargo build"},"error":"exit 1"}}));
        part("prt_6", "msg_2", 1790000002003, json!({"type":"text","text":"Fixed."}));
        msg("msg_3", "ses_sub", 1790000003000, json!({"role":"user"}));
        part("prt_7", "msg_3", 1790000003000, json!({"type":"text","text":"sub task"}));
    }

    #[test]
    fn opencode_sqlite_sessions_with_tools_usage_and_no_subagents() {
        let dir = tmp("oc");
        opencode_v1_db(&dir.join("opencode.db"));
        let convs = read_opencode_store(&dir);
        assert_eq!(convs.len(), 1, "sub-agent session skipped");
        let c = &convs[0];
        assert_eq!(c.id, "opencode:ses_1");
        assert_eq!(c.platform, "opencode");
        assert_eq!(c.cwd, "/work/proj");
        assert_eq!(c.title, "proj · Fix the build");
        assert_eq!(c.source_path, dir.join("opencode.db").to_string_lossy());
        assert_eq!(
            shape(c),
            vec![
                ("human", "text"),
                ("assistant", "thinking"),
                ("assistant", "tool_use"),
                ("assistant", "tool_result"),
                ("assistant", "tool_use"),
                ("assistant", "tool_result"),
                ("assistant", "text"),
            ]
        );
        let edit = meta(&c.messages[2]);
        assert_eq!(edit["tool"], "Edit");
        assert_eq!(edit["input"]["file_path"], "/work/proj/a.rs");
        assert_eq!(edit["input"]["old_string"], "a");
        assert_eq!(edit["callId"], "call_1");
        assert_eq!(meta(&c.messages[4])["tool"], "Bash");
        assert_eq!(meta(&c.messages[5])["isError"], true);
        assert_eq!(c.messages[6].model.as_deref(), Some("glm-5"));
        assert_eq!(c.usage, TokenUsage { input: 100, output: 25, cache_read: 50, cache_write: 0 });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_json_storage() {
        let dir = tmp("ocjson");
        let st = dir.join("storage");
        let w = |p: PathBuf, v: Value| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, v.to_string()).unwrap();
        };
        w(st.join("session/proj1/ses_9.json"), json!({"id":"ses_9","title":"New session - 2026-01-01T00:00:00.000Z","directory":"/w/app","time":{"created":1,"updated":2}}));
        w(st.join("message/ses_9/msg_a.json"), json!({"id":"msg_a","role":"user","time":{"created":1790000000000_i64}}));
        w(st.join("part/msg_a/prt_a.json"), json!({"type":"text","text":"hello"}));
        w(st.join("message/ses_9/msg_b.json"), json!({"id":"msg_b","role":"assistant","modelID":"m","time":{"created":1790000001000_i64},"error":{"name":"MessageAbortedError"}}));
        w(st.join("part/msg_b/prt_b.json"), json!({"type":"tool","tool":"patch","callID":"p1","state":{"status":"completed","input":{"patchText":"*** Begin Patch"},"output":"done"}}));
        let convs = read_opencode_store(&dir);
        assert_eq!(convs.len(), 1);
        let c = &convs[0];
        assert_eq!(c.title, "app · hello", "placeholder title replaced");
        assert_eq!(shape(c), vec![("human", "text"), ("assistant", "tool_use"), ("assistant", "tool_result"), ("meta", "text")]);
        assert_eq!(meta(&c.messages[1])["input"]["patch"], "*** Begin Patch");
        assert_eq!(meta(&c.messages[3])["event"], "interrupted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_v2_tables() {
        let dir = tmp("oc2");
        let conn = Connection::open(dir.join("opencode.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, title TEXT, directory TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL, data TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
             CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             INSERT INTO session_v2 VALUES ('ses_p', 'Parts', '/tmp/p', 1000, 5000);
             INSERT INTO session_message VALUES ('m1', 'ses_p', 'user', 1, '{\"text\":\"Hello\"}', 1790000000000, 1790000000000);
             INSERT INTO session_message VALUES ('m2', 'ses_p', 'assistant', 2, '{\"content\":[]}', 1790000001000, 1790000001000);
             INSERT INTO session_part VALUES ('m2', 'ses_p', 1, 'text', NULL, 0, 0, '{\"text\":\"Answer\"}');
             INSERT INTO session_part VALUES ('m2', 'ses_p', 0, 'reasoning', NULL, 0, 0, '{\"text\":\"think\"}');",
        )
        .unwrap();
        drop(conn);
        let convs = read_opencode_store(&dir);
        assert_eq!(convs.len(), 1);
        assert_eq!(shape(&convs[0]), vec![("human", "text"), ("assistant", "thinking"), ("assistant", "text")]);
        assert_eq!(convs[0].title, "p · Parts");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gemini_jsonl_replay_tools_and_cwd() {
        let dir = tmp("gem");
        let proj = dir.join("hash1");
        std::fs::create_dir_all(proj.join("chats")).unwrap();
        std::fs::write(proj.join(".project_root"), "/work/site\n").unwrap();
        let path = proj.join("chats/session-2026-10-04T10-00-abcd.jsonl");
        write_lines(&path, &[
            json!({"sessionId":"sess-1","projectHash":"h","startTime":"2026-10-04T10:00:00Z"}),
            json!({"id":"u0","timestamp":"2026-10-04T10:00:00Z","type":"user","content":[{"text":"<session_context>env</session_context>"}]}),
            json!({"id":"u1","timestamp":"2026-10-04T10:00:01Z","type":"user","content":[{"text":"add a footer"}]}),
            json!({"id":"g1","timestamp":"2026-10-04T10:00:02Z","type":"gemini","content":"draft"}),
            json!({"id":"g1","timestamp":"2026-10-04T10:00:02Z","type":"gemini","model":"gemini-3-pro","content":"Done.",
                   "thoughts":[{"subject":"Plan","description":"edit html"}],
                   "tokens":{"input":120,"output":30,"cached":100,"thoughts":4},
                   "toolCalls":[
                     {"id":"t1","name":"replace","args":{"file_path":"/work/site/i.html","old_string":"a","new_string":"b"},"status":"success","resultDisplay":{"fileDiff":"--- a\n+++ b"}},
                     {"id":"t2","name":"run_shell_command","args":{"command":"npm test"},"status":"error","result":[{"functionResponse":{"response":{"error":"boom"}}}]}
                   ]}),
            json!({"id":"u2","timestamp":"2026-10-04T10:00:03Z","type":"user","content":"dropped"}),
            json!({"$rewindTo":"u2"}),
            json!({"id":"u3","timestamp":"2026-10-04T10:00:04Z","type":"user","content":"/compress"}),
            json!({"$set":{"summary":"Add a footer"}}),
        ]);
        let c = parse_gemini_session(&path).unwrap();
        assert_eq!(c.id, "gemini:sess-1");
        assert_eq!(c.cwd, "/work/site");
        assert_eq!(c.title, "site · Add a footer");
        assert_eq!(
            shape(&c),
            vec![
                ("meta", "text"),
                ("human", "text"),
                ("assistant", "thinking"),
                ("assistant", "text"),
                ("assistant", "tool_use"),
                ("assistant", "tool_result"),
                ("assistant", "tool_use"),
                ("assistant", "tool_result"),
                ("meta", "text"),
            ]
        );
        assert_eq!(c.messages[3].text, "Done.");
        assert_eq!(c.messages[3].model.as_deref(), Some("gemini-3-pro"));
        assert_eq!(meta(&c.messages[4])["tool"], "Edit");
        assert_eq!(meta(&c.messages[6])["tool"], "Bash");
        assert_eq!(meta(&c.messages[7])["isError"], true);
        assert!(c.messages[7].text.contains("boom"));
        assert_eq!(meta(&c.messages[8])["event"], "command");
        assert_eq!(c.usage, TokenUsage { input: 20, output: 34, cache_read: 100, cache_write: 0 });
        // A legacy .json beside its migrated .jsonl is not read twice.
        let legacy = path.with_extension("json");
        std::fs::write(&legacy, r#"{"sessionId":"sess-1","messages":[]}"#).unwrap();
        assert!(parse_gemini_session(&legacy).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn copilot_events_workspace_and_usage() {
        let dir = tmp("cop");
        let sdir = dir.join("0cb916db-0000-4000-8000-000000000001");
        let path = sdir.join("events.jsonl");
        write_lines(&path, &[
            json!({"type":"session.start","timestamp":"2026-10-10T09:07:56.748Z","data":{"sessionId":"0cb916db-0000-4000-8000-000000000001","context":{"cwd":"/work/project"}}}),
            json!({"type":"user.message","timestamp":"2026-10-10T09:08:00.043Z","data":{"content":"Fix the build","messageId":"u1"}}),
            json!({"type":"session.usage_record","timestamp":"2026-10-10T09:08:01.000Z","data":{"usage":{"model":"gpt-5-mini","inputTokens":100,"outputTokens":12,"cacheReadTokens":30,"cacheWriteTokens":0}}}),
            json!({"type":"assistant.message","timestamp":"2026-10-10T09:08:02.000Z","data":{"content":"Running tests","reasoningText":"Think first","toolRequests":[
                {"toolCallId":"intent","name":"report_intent","arguments":{"intent":"Fixing"}},
                {"toolCallId":"t1","name":"bash","arguments":"{\"command\":\"cargo test\"}"},
                {"toolCallId":"t2","name":"edit","arguments":{"path":"/w/a.rs","old_str":"x","new_str":"y"}}
            ]}}),
            json!({"type":"tool.execution_complete","timestamp":"2026-10-10T09:08:03.000Z","data":{"toolCallId":"intent","success":true,"result":{"content":"Intent logged"}}}),
            json!({"type":"tool.execution_complete","timestamp":"2026-10-10T09:08:04.000Z","data":{"toolCallId":"t1","success":false,"error":{"message":"Command blocked"}}}),
            json!({"type":"tool.execution_complete","timestamp":"2026-10-10T09:08:04.500Z","data":{"toolCallId":"t2","success":true,"result":{"content":"edited"}}}),
            json!({"type":"assistant.message","timestamp":"2026-10-10T09:08:05.000Z","data":{"content":"inner","parentToolCallId":"t1"}}),
            json!({"type":"assistant.message","timestamp":"2026-10-10T09:08:06.000Z","data":{"content":"Done","outputTokens":5}}),
        ]);
        let c = parse_copilot_session(&path).unwrap();
        assert_eq!(c.id, "copilot:0cb916db-0000-4000-8000-000000000001");
        assert_eq!(c.cwd, "/work/project");
        assert_eq!(c.title, "project · Fix the build");
        assert_eq!(
            shape(&c),
            vec![
                ("human", "text"),
                ("assistant", "thinking"),
                ("assistant", "text"),
                ("assistant", "tool_use"),
                ("assistant", "tool_use"),
                ("assistant", "tool_result"),
                ("assistant", "tool_result"),
                ("assistant", "text"),
            ]
        );
        assert_eq!(meta(&c.messages[3])["input"]["command"], "cargo test");
        let edit = meta(&c.messages[4]);
        assert_eq!((edit["tool"].as_str(), edit["input"]["file_path"].as_str()), (Some("Edit"), Some("/w/a.rs")));
        assert_eq!(meta(&c.messages[5])["isError"], true);
        assert_eq!(c.messages[7].model.as_deref(), Some("gpt-5-mini"));
        assert_eq!(c.usage, TokenUsage { input: 70, output: 12, cache_read: 30, cache_write: 0 });

        std::fs::write(sdir.join("workspace.yaml"), "id: 0cb916db-0000-4000-8000-000000000001\ncwd: /other\nname: \"Build fix\"\nsummary: |\n  multi\n").unwrap();
        let c = parse_copilot_session(&path).unwrap();
        assert_eq!((c.cwd.as_str(), c.title.as_str()), ("/other", "other · Build fix"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qoder_reuses_claude_schema_with_its_own_ids() {
        let dir = tmp("qoder");
        let path = dir.join("proj/session-q.jsonl");
        write_lines(&path, &[
            json!({"type":"user","cwd":"/work/repo","uuid":"u1","timestamp":"2026-10-22T00:00:00Z","message":{"role":"user","content":"Fix Qoder integration"}}),
            json!({"type":"assistant","uuid":"a1","timestamp":"2026-10-22T00:01:00Z","message":{"role":"assistant","model":"qwen","content":[{"type":"text","text":"Done"}]}}),
        ]);
        let c = parse_qoder_session(&path).unwrap();
        assert_eq!(c.id, "qoder:session-q");
        assert_eq!(c.platform, "qoder");
        assert_eq!(c.cwd, "/work/repo");
        assert!(c.messages.iter().all(|m| m.id.starts_with("qoder:")));
        assert_eq!(shape(&c), vec![("human", "text"), ("assistant", "text")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn antigravity_steps_pair_results_and_read_the_index() {
        let dir = tmp("agy");
        let app = dir.join("antigravity-cli");
        let path = app.join("brain/conv-1/.system_generated/logs/transcript_full.jsonl");
        write_lines(&path, &[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-24T14:03:03Z",
                   "content":"<USER_REQUEST>\nlist files\n</USER_REQUEST>\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to Gemini 4 Neon (Medium). No need to comment.\n</USER_SETTINGS_CHANGE>"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-24T14:03:04Z","model":"gemini-4-neon-medium",
                   "input_tokens":100,"cache_read_tokens":900,"output_tokens":10,"thinking":"use ls",
                   "tool_calls":[{"name":"run_command","args":{"CommandLine":"ls","toolSummary":"List"}},{"name":"edit_file","args":{"Path":"/w/a.txt","Target":"x","Replacement":"y"}}]}),
            json!({"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-24T14:03:05Z",
                   "content":"Created At: 2026-11-24T22:11:07+08:00\nCompleted At: 2026-11-24T22:11:12+08:00\nCommand exited with code 1.\n\nCommand output:\nnope"}),
            json!({"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-24T14:03:06Z","content":"Edited."}),
            json!({"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-24T14:03:07Z",
                   "content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\nReminder\n</SYSTEM_MESSAGE>"}),
            json!({"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-24T14:03:08Z","content":"All done."}),
        ]);
        let conn = Connection::open(app.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id TEXT, title TEXT, workspace_uris TEXT, nesting_depth INTEGER, agent_name TEXT);
             INSERT INTO conversation_summaries VALUES ('conv-1', 'List the files', '[\"file:///Users/me/my%20proj\"]', 0, '');
             INSERT INTO conversation_summaries VALUES ('conv-sub', 'sub', '[]', 1, 'helper');",
        )
        .unwrap();
        drop(conn);
        let c = parse_antigravity_session(&path).unwrap();
        assert_eq!(c.id, "agy:conv-1");
        assert_eq!(c.platform, "antigravity");
        assert_eq!(c.cwd, "/Users/me/my proj");
        assert_eq!(c.title, "my proj · List the files");
        assert_eq!(
            shape(&c),
            vec![
                ("human", "text"),
                ("assistant", "thinking"),
                ("assistant", "tool_use"),
                ("assistant", "tool_use"),
                ("assistant", "tool_result"),
                ("assistant", "tool_result"),
                ("meta", "text"),
                ("assistant", "text"),
            ]
        );
        assert_eq!(c.messages[0].text, "list files");
        let bash = meta(&c.messages[2]);
        assert_eq!((bash["tool"].as_str(), bash["input"]["command"].as_str()), (Some("Bash"), Some("ls")));
        let edit = meta(&c.messages[3]);
        assert_eq!((edit["tool"].as_str(), edit["input"]["old_string"].as_str()), (Some("Edit"), Some("x")));
        let r1 = meta(&c.messages[4]);
        assert_eq!((r1["callId"].as_str(), r1["isError"].as_bool()), (bash["callId"].as_str(), Some(true)));
        assert!(!c.messages[4].text.contains("Created At"));
        assert_eq!(meta(&c.messages[5])["callId"], edit["callId"]);
        assert_eq!(c.messages[6].text, "Reminder");
        assert_eq!(c.messages[7].model.as_deref(), Some("gemini-4-neon-medium"), "inherited from the last step");
        assert_eq!(c.messages[2].model.as_deref(), Some("gemini-4-neon-medium"));
        assert_eq!(c.usage, TokenUsage { input: 100, output: 10, cache_read: 900, cache_write: 0 });

        // A sub-agent conversation listed in the index is not imported.
        let sub = app.join("brain/conv-sub/.system_generated/logs/transcript_full.jsonl");
        write_lines(&sub, &[json!({"type":"USER_INPUT","content":"<USER_REQUEST>x</USER_REQUEST>"})]);
        assert!(parse_antigravity_session(&sub).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
