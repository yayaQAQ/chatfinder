// Proactively discover conversation histories written by local coding agents
// (Claude Code, Codex CLI, Pi Desktop, DeepSeek Harness) and import them into the same conversation store the
// ZIP importer feeds. Reading is on-demand: nothing is imported until the user
// confirms in the UI. We only pull natural-language user/assistant turns —
// tool calls, thinking blocks, and instruction wrappers are skipped so the
// stored transcript stays readable and the FTS index stays clean.

use crate::import::{persist_conversations, ProgressFn};
use crate::models::{ImportSummary, NormalizedConversation, NormalizedMessage};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// A discovered agent tool with a count of the sessions found on disk. Always
/// one entry per known tool (see `tool_defs`) — unlike a "found or omitted"
/// list, this lets the UI offer a manual folder picker for a tool even when
/// its default directory couldn't be read (missing, moved, or — on a sandboxed
/// macOS build — blocked by the App Sandbox with no persisted grant).
#[derive(Debug, Serialize, Clone)]
pub struct AgentSource {
    pub tool: String,          // stable id, e.g. "claude-code" | "codex" | "pi" | "deepseek-harness"
    pub label: String,         // human label, e.g. "Claude Code"
    pub dir: String,           // absolute directory that was scanned (empty if unresolvable)
    pub session_count: usize,  // number of parseable session files
    pub message_count: usize,  // total user/assistant turns across sessions
    pub accessible: bool,      // false if the directory couldn't be read at all
}

struct ToolDef {
    tool: &'static str,
    label: &'static str,
    dir: fn() -> Option<PathBuf>,
    /// File-name suffix that marks a session transcript under `dir`.
    file_suffix: &'static str,
    parse: fn(&Path) -> Option<NormalizedConversation>,
}

fn claude_code_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".claude").join("projects"))
}

fn codex_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".codex").join("sessions"))
}

fn pi_desktop_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".pi-desktop").join("sessions"))
}

fn deepseek_harness_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".dsh").join("sessions"))
}

/// `overrides` lets the caller (frontend, via a manual folder picker) point a
/// tool at a directory other than its default — used when the default path
/// doesn't exist, moved, or isn't readable (e.g. a sandboxed macOS build
/// without a persisted grant for `~/.claude`). The override is session-only:
/// nothing is written to disk here, the caller re-supplies it each call.
fn resolve_dir(def: &ToolDef, overrides: &HashMap<String, String>) -> Option<PathBuf> {
    if let Some(p) = overrides.get(def.tool) {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    (def.dir)()
}

fn tool_defs() -> Vec<ToolDef> {
    vec![
        ToolDef {
            tool: "claude-code",
            label: "Claude Code",
            dir: claude_code_dir,
            file_suffix: ".jsonl",
            parse: parse_claude_code_session,
        },
        ToolDef {
            tool: "codex",
            label: "Codex",
            dir: codex_dir,
            file_suffix: ".jsonl",
            parse: parse_codex_session,
        },
        ToolDef {
            tool: "pi",
            label: "Pi Desktop",
            dir: pi_desktop_dir,
            file_suffix: ".jsonl",
            parse: parse_pi_session,
        },
        ToolDef {
            tool: "deepseek-harness",
            label: "DeepSeek Harness",
            dir: deepseek_harness_dir,
            file_suffix: ".jsonl.zstd",
            parse: parse_deepseek_harness_session,
        },
    ]
}

/// Recursively collect every file beneath `root` whose name ends in `suffix`.
fn collect_session_files(root: &Path, suffix: &str, out: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_session_files(&path, suffix, out);
        } else if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(suffix)) {
            out.push(path);
        }
    }
}

/// Scan every known tool's directory (default path, or the caller-supplied
/// override) and report what each holds. Always returns one entry per known
/// tool — including ones that are empty, missing, or unreadable — so the UI
/// can offer a manual folder picker for exactly the tools that need it.
pub fn scan_agent_sources(overrides: &HashMap<String, String>) -> Vec<AgentSource> {
    let mut sources = Vec::new();
    for def in tool_defs() {
        let dir = resolve_dir(&def, overrides);
        let accessible = dir.as_deref().map(is_readable_dir).unwrap_or(false);

        let mut session_count = 0usize;
        let mut message_count = 0usize;
        if accessible {
            let mut files = Vec::new();
            collect_session_files(dir.as_deref().unwrap(), def.file_suffix, &mut files);
            for path in &files {
                if let Some(conv) = (def.parse)(path) {
                    if conv.messages.is_empty() {
                        continue;
                    }
                    session_count += 1;
                    message_count += conv.messages.len();
                }
            }
        }

        sources.push(AgentSource {
            tool: def.tool.to_string(),
            label: def.label.to_string(),
            dir: dir.map(|d| d.to_string_lossy().to_string()).unwrap_or_default(),
            session_count,
            message_count,
            accessible,
        });
    }
    sources
}

fn is_readable_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok()
}

/// Parse + persist sessions for the requested tools. `tools` is a list of
/// `AgentSource.tool` ids; an empty list imports every supported tool.
/// `overrides` mirrors `scan_agent_sources` — same session-only directory
/// overrides picked via the manual folder picker.
pub fn import_agent_sessions(
    conn: &mut Connection,
    tools: &[String],
    overrides: &HashMap<String, String>,
    batch_id: &str,
    on_progress: Option<ProgressFn>,
) -> Result<ImportSummary, String> {
    let want = |t: &str| tools.is_empty() || tools.iter().any(|x| x == t);

    let mut conversations: Vec<NormalizedConversation> = Vec::new();
    let mut tools_used: Vec<&str> = Vec::new();

    for def in tool_defs() {
        if !want(def.tool) {
            continue;
        }
        let Some(dir) = resolve_dir(&def, overrides) else { continue };
        if !is_readable_dir(&dir) {
            continue;
        }
        let mut files = Vec::new();
        collect_session_files(&dir, def.file_suffix, &mut files);
        let before = conversations.len();
        for path in &files {
            if let Some(conv) = (def.parse)(path) {
                if !conv.messages.is_empty() {
                    conversations.push(conv);
                }
            }
        }
        if conversations.len() > before {
            tools_used.push(def.tool);
        }
    }

    let total = conversations.len() as i64;
    let now = chrono::Utc::now().to_rfc3339();

    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let (added, updated, skipped) =
        persist_conversations(&tx, &conversations, batch_id, &now, on_progress)?;

    let platform = if tools_used.len() == 1 {
        tools_used[0].to_string()
    } else {
        "agent".to_string()
    };
    tx.execute(
        "INSERT INTO import_batches (id, source_file, platform, imported_at, added_count, updated_count, skipped_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![batch_id, "local-agent-scan", platform, now, added, updated, skipped],
    )
    .map_err(|e| e.to_string())?;

    tx.commit().map_err(|e| e.to_string())?;

    Ok(ImportSummary {
        platform,
        added,
        updated,
        skipped,
        total_in_file: total,
    })
}

// ─── Shared content extraction ───────────────────────────────────────────────

/// Pull every content block out of a message `content` field (string or array
/// of typed blocks) as `(kind, text)` pairs. Unlike the old text-only
/// extraction, tool_use / tool_result / thinking are kept — tagged with their
/// kind so the frontend can filter which parts to show. tool_use and
/// tool_result are formatted as markdown code blocks; text and thinking are
/// returned verbatim.
fn extract_blocks(content: &Value) -> Vec<(String, String)> {
    match content {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                vec![]
            } else {
                vec![("text".to_string(), t.to_string())]
            }
        }
        Value::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                let ty = item.get("type").and_then(Value::as_str).unwrap_or("");
                match ty {
                    "text" | "input_text" | "output_text" | "" => {
                        let s = item
                            .get("text")
                            .or_else(|| item.get("input_text"))
                            .or_else(|| item.get("output_text"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !s.trim().is_empty() {
                            out.push(("text".to_string(), s.to_string()));
                        }
                    }
                    "tool_use" => out.push(("tool_use".to_string(), format_tool_use(item))),
                    "tool_result" => out.push(("tool_result".to_string(), format_tool_result(item))),
                    "thinking" => {
                        let s = item.get("thinking").and_then(Value::as_str).unwrap_or("");
                        if !s.trim().is_empty() {
                            out.push(("thinking".to_string(), s.to_string()));
                        }
                    }
                    "image" => {
                        if let Some(source) = item.get("source") {
                            let src_type = source.get("type").and_then(Value::as_str).unwrap_or("");
                            if src_type == "base64" {
                                let media_type = source
                                    .get("media_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("image/png");
                                let data = source.get("data").and_then(Value::as_str).unwrap_or("");
                                if !data.is_empty() {
                                    out.push((
                                        "text".to_string(),
                                        format!("![](<data:{media_type};base64,{data}>)"),
                                    ));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Render a `tool_use` block as markdown. Write/Edit become a code block
/// (language guessed from the file extension); Bash becomes a bash block;
/// everything else collapses to a one-line summary. The tool name + target are
/// kept as a language-neutral inline-code prefix; the localized category label
/// ("Tool call" / "工具调用") is rendered by the frontend from `kind`.
fn format_tool_use(block: &Value) -> String {
    let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
    let input = block.get("input");
    match name {
        "Write" => {
            let path = input
                .and_then(|i| i.get("file_path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let code = input
                .and_then(|i| i.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let lang = language_from_path(path);
            format!("`Write {path}`\n\n```{lang}\n{code}\n```")
        }
        "Edit" => {
            let path = input
                .and_then(|i| i.get("file_path"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let code = input
                .and_then(|i| i.get("new_string"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let lang = language_from_path(path);
            format!("`Edit {path}`\n\n```{lang}\n{code}\n```")
        }
        "Bash" => {
            let command = input
                .and_then(|i| i.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("`Bash`\n\n```bash\n{command}\n```")
        }
        _ => {
            let detail = match input {
                Some(Value::Object(m)) => m
                    .get("file_path")
                    .or_else(|| m.get("pattern"))
                    .or_else(|| m.get("url"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                _ => "",
            };
            if detail.is_empty() {
                format!("`{name}`")
            } else {
                format!("`{name} {detail}`")
            }
        }
    }
}

/// Render a `tool_result` block (diff / file content / command output) as a
/// plain code block. No language hint — the content type is ambiguous. The
/// localized "Tool result" label is added by the frontend from `kind`.
fn format_tool_result(block: &Value) -> String {
    let content = block.get("content").and_then(Value::as_str).unwrap_or("");
    format!("```\n{content}\n```")
}

/// Best-effort syntax language from a file extension, defaulting to plaintext.
fn language_from_path(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "py" | "pyw" => "python",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" | "sass" => "scss",
        "json" => "json",
        "md" | "markdown" => "markdown",
        "sh" | "bash" | "zsh" => "bash",
        "yml" | "yaml" => "yaml",
        "toml" => "toml",
        "sql" => "sql",
        "go" => "go",
        "java" => "java",
        "c" | "h" => "c",
        "cpp" | "hpp" | "cc" | "hh" => "cpp",
        "rb" => "ruby",
        "php" => "php",
        "swift" => "swift",
        "kt" | "kts" => "kotlin",
        "vue" => "vue",
        "svelte" => "svelte",
        "xml" => "xml",
        _ => "plaintext",
    }
}

fn basename(path: &str) -> Option<String> {
    let normalized = path.trim().trim_end_matches(['/', '\\']);
    normalized
        .split(['/', '\\'])
        .next_back()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn build_title(cwd: Option<&str>, first_user: Option<&str>) -> String {
    let project = cwd.and_then(basename);
    let snippet = first_user.map(|s| {
        let one_line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
        let trimmed: String = one_line.chars().take(60).collect();
        if one_line.chars().count() > 60 {
            format!("{trimmed}…")
        } else {
            trimmed
        }
    });
    match (project, snippet) {
        (Some(p), Some(s)) if !s.is_empty() => format!("{p} · {s}"),
        (Some(p), _) => p,
        (None, Some(s)) if !s.is_empty() => s,
        _ => "未命名会话".to_string(),
    }
}

/// Claude Code and Codex both write CLI-injected content (local slash-command
/// output, hook results, `<environment_context>` wrappers, …) into the
/// session log as ordinary `role: "user"` turns — that's just the mechanism
/// they use to feed local context back to the model, not something the human
/// actually typed. Both wrap it in bare `<tag>...</tag>` markup, which real
/// prose essentially never starts a message with, so that's the signal used
/// to tell it apart from an actual human turn.
///
/// Exception: Claude Code wraps text the human *pasted* in
/// `<pasted_content id="…">…</pasted_content id="…">`, so a turn that begins
/// with a paste is still real human input.
fn is_synthetic_local_wrapper(text: &str) -> bool {
    let t = text.trim();
    t.starts_with('<') && t.contains("</") && !t.starts_with("<pasted_content")
}

// ─── Claude Code (~/.claude/projects/**/<session>.jsonl) ─────────────────────

fn parse_claude_code_session(path: &Path) -> Option<NormalizedConversation> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let session_id = path.file_stem()?.to_str()?.to_string();
    let mut cwd: Option<String> = None;
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;

    for line in reader.lines().map_while(Result::ok) {
        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
        if ty != "user" && ty != "assistant" {
            continue;
        }
        if cwd.is_none() {
            cwd = value.get("cwd").and_then(Value::as_str).map(String::from);
        }
        let message = match value.get("message") {
            Some(m) => m,
            None => continue,
        };
        let ts = value.get("timestamp").and_then(Value::as_str).map(String::from);
        let turn_uuid = value.get("uuid").and_then(Value::as_str).map(String::from);
        // Only assistant turns carry `message.model`; a session can switch
        // models mid-way (/model, or a subagent on a different one), so this
        // is read per turn rather than once for the file.
        let turn_model = message.get("model").and_then(Value::as_str).map(String::from);

        // Split the turn's content into per-block messages so tool calls,
        // results, and thinking are preserved (tagged by `kind`) and filterable.
        let blocks = message.get("content").map(extract_blocks).unwrap_or_default();
        if blocks.is_empty() {
            continue;
        }
        if created_at.is_none() {
            created_at = ts.clone();
        }
        if ts.is_some() {
            updated_at = ts.clone();
        }
        for (i, (kind, text)) in blocks.into_iter().enumerate() {
            // "meta" = CLI-injected local content riding on a user-role turn —
            // shown in the transcript but kept out of the human-input count/nav
            // and search role scoping. Tool output (tool_use/tool_result/thinking)
            // is agent-side work, so it's tagged "assistant", never "human".
            let sender = match kind.as_str() {
                "tool_use" | "tool_result" | "thinking" => "assistant".to_string(),
                _ if ty != "user" => "assistant".to_string(),
                _ if is_synthetic_local_wrapper(&text) => "meta".to_string(),
                _ => "human".to_string(),
            };
            let msg_id = turn_uuid
                .clone()
                .map(|u| format!("{u}_{i}"))
                .unwrap_or_else(|| format!("{session_id}_{}", messages.len()));
            let model = if sender == "assistant" { turn_model.clone() } else { None };
            messages.push(NormalizedMessage {
                id: msg_id,
                sender,
                text,
                created_at: ts.clone(),
                kind,
                model,
            });
        }
    }

    if messages.is_empty() {
        return None;
    }

    let first_user = messages
        .iter()
        .find(|m| m.sender == "human")
        .map(|m| m.text.as_str());
    let title = build_title(cwd.as_deref(), first_user);

    Some(NormalizedConversation {
        id: format!("cc:{session_id}"),
        platform: "claude-code".to_string(),
        title,
        summary: cwd.clone().unwrap_or_default(),
        cwd: cwd.unwrap_or_default(),
        source_path: path.to_string_lossy().into_owned(),
        url: String::new(),
        created_at,
        updated_at,
        messages,
    })
}

// ─── Codex CLI (~/.codex/sessions/**/rollout-*.jsonl) ────────────────────────

fn parse_codex_session(path: &Path) -> Option<NormalizedConversation> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    // Codex records the model on the session/turn envelope rather than on the
    // message itself; `turn_context` is re-emitted whenever it changes, so we
    // carry the latest one forward onto the assistant turns that follow.
    let mut current_model: Option<String> = None;

    for line in reader.lines().map_while(Result::ok) {
        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = value.get("timestamp").and_then(Value::as_str).map(String::from);

        if ty == "turn_context" {
            if let Some(m) = value
                .get("payload")
                .and_then(|p| p.get("model"))
                .and_then(Value::as_str)
            {
                current_model = Some(m.to_string());
            }
            continue;
        }

        if ty == "session_meta" {
            let payload = value.get("payload");
            // Keep the FIRST session_meta, not the last. A resumed session
            // writes a second one describing the session it forked from, and
            // that parent id is shared by every file resumed off it — taking
            // the last one collapsed 74 Codex sessions into 31 ids, so 43 were
            // lost and the survivors swapped content on every rescan. The first
            // entry is the file's own identity and matches its filename uuid.
            if session_id.is_none() {
                session_id = payload
                    .and_then(|p| p.get("id"))
                    .and_then(Value::as_str)
                    .map(String::from);
            }
            if cwd.is_none() {
                cwd = payload
                    .and_then(|p| p.get("cwd"))
                    .and_then(Value::as_str)
                    .map(String::from);
            }
            if current_model.is_none() {
                current_model = payload
                    .and_then(|p| p.get("model").or_else(|| {
                        p.get("collaboration_mode").and_then(|c| c.get("model"))
                    }))
                    .and_then(Value::as_str)
                    .map(String::from);
            }
            if created_at.is_none() {
                created_at = ts;
            }
            continue;
        }

        if ty != "response_item" {
            continue;
        }
        let payload = match value.get("payload") {
            Some(p) => p,
            None => continue,
        };
        if payload.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
        // Only real conversation turns — skip developer/system/instruction roles.
        if role != "user" && role != "assistant" {
            continue;
        }
        let blocks = payload.get("content").map(extract_blocks).unwrap_or_default();
        if blocks.is_empty() {
            continue;
        }
        if created_at.is_none() {
            created_at = ts.clone();
        }
        if ts.is_some() {
            updated_at = ts.clone();
        }
        let sid = session_id.clone().unwrap_or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("codex")
                .to_string()
        });
        for (kind, text) in blocks {
            // Skip Codex's <environment_context>/<user_instructions> wrapper —
            // a synthetic local-context user turn, not a human message.
            if role == "user" && kind == "text" && is_synthetic_local_wrapper(&text) {
                continue;
            }
            let sender = match kind.as_str() {
                "tool_use" | "tool_result" | "thinking" => "assistant".to_string(),
                _ if role == "user" => "human".to_string(),
                _ => "assistant".to_string(),
            };
            let model = if sender == "assistant" { current_model.clone() } else { None };
            messages.push(NormalizedMessage {
                id: format!("{sid}_{}", messages.len()),
                sender,
                text,
                created_at: ts.clone(),
                kind,
                model,
            });
        }
    }

    if messages.is_empty() {
        return None;
    }

    let session_id = session_id.or_else(|| {
        path.file_stem().and_then(|s| s.to_str()).map(String::from)
    })?;

    let first_user = messages
        .iter()
        .find(|m| m.sender == "human")
        .map(|m| m.text.as_str());
    let title = build_title(cwd.as_deref(), first_user);

    Some(NormalizedConversation {
        id: format!("codex:{session_id}"),
        platform: "codex".to_string(),
        title,
        summary: cwd.clone().unwrap_or_default(),
        cwd: cwd.unwrap_or_default(),
        source_path: path.to_string_lossy().into_owned(),
        url: String::new(),
        created_at,
        updated_at,
        messages,
    })
}

// ─── Pi Desktop (~/.pi-desktop/sessions/<session>.jsonl) ─────────────────────

/// What Pi keeps about a session outside its transcript. The JSONL only holds
/// the messages; the title and the project directory live in `pi.sqlite`
/// beside the `sessions/` folder.
struct PiSessionMeta {
    title: Option<String>,
    cwd: Option<String>,
    deleted: bool,
}

/// Best-effort lookup in `<sessions>/../pi.sqlite`. Opened read-only — Pi is
/// usually running and owns the database. Any failure (no database, a picked
/// folder whose parent the sandbox can't read, a schema change in a newer Pi)
/// just means the session is imported without a stored title or directory.
fn pi_session_meta(sessions_dir: &Path, session_id: &str) -> Option<PiSessionMeta> {
    let db_path = sessions_dir.parent()?.join("pi.sqlite");
    if !db_path.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    conn.query_row(
        "SELECT s.title, s.title_source, p.path, s.deleted_at
         FROM sessions s LEFT JOIN projects p ON p.id = s.project_id
         WHERE s.id = ?1",
        [session_id],
        |r| {
            let title: Option<String> = r.get(0)?;
            let title_source: Option<String> = r.get(1)?;
            let deleted_at: Option<i64> = r.get(3)?;
            Ok(PiSessionMeta {
                // A "default" title is the placeholder Pi gives every new task
                // (新建任务), not something describing this session.
                title: title
                    .filter(|t| !t.trim().is_empty())
                    .filter(|_| title_source.as_deref() != Some("default")),
                cwd: r.get::<_, Option<String>>(2)?.filter(|p| !p.is_empty()),
                deleted: deleted_at.is_some(),
            })
        },
    )
    .ok()
}

/// Pi names a tool's target `path` and sends Edit as a line-anchored patch in
/// `ops`; reshape its call into the Claude Code `tool_use` form so it renders
/// through the same `format_tool_use`.
fn pi_tool_as_tool_use(block: &Value) -> Value {
    let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
    let mut input = match block.get("args") {
        Some(Value::Object(m)) => m.clone(),
        _ => serde_json::Map::new(),
    };
    if matches!(name, "Read" | "Write" | "Edit") {
        if let Some(p) = input.get("path").cloned() {
            input.entry("file_path").or_insert(p);
        }
    }
    if name == "Edit" {
        if let Some(o) = input.get("ops").cloned() {
            input.entry("new_string").or_insert(o);
        }
    }
    serde_json::json!({ "name": name, "input": input })
}

fn pi_tool_result_text(block: &Value) -> String {
    let parts = block
        .get("result")
        .and_then(|r| r.get("content"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    parts.join("\n")
}

fn parse_pi_session(path: &Path) -> Option<NormalizedConversation> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut session_id = path.file_stem()?.to_str()?.to_string();
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;

    for line in reader.lines().map_while(Result::ok) {
        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = value.get("createdAt").and_then(Value::as_str).map(String::from);

        if ty == "session" {
            if let Some(id) = value.get("sessionId").and_then(Value::as_str) {
                session_id = id.to_string();
            }
            if created_at.is_none() {
                created_at = ts;
            }
            continue;
        }
        if ty != "message" {
            continue;
        }
        let meta = value.get("meta");
        // Turns a delegated subagent ran are written inline, tagged with the
        // Task call that spawned them. The Task result already carries what the
        // subagent reported back, so its inner turns would only interleave a
        // second conversation into this one.
        if meta.and_then(|m| m.get("parentToolCallId")).is_some() {
            continue;
        }
        let role = value.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" && role != "tool" {
            continue;
        }
        let turn_id = value.get("id").and_then(Value::as_str).map(String::from);
        let turn_model = meta
            .and_then(|m| m.get("modelId"))
            .and_then(Value::as_str)
            .map(String::from);

        let mut blocks: Vec<(String, String)> = Vec::new();
        for block in value.get("blocks").and_then(Value::as_array).into_iter().flatten() {
            let bty = block.get("type").and_then(Value::as_str).unwrap_or("");
            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
            match bty {
                "text" if !text.trim().is_empty() => blocks.push(("text".to_string(), text.to_string())),
                "thinking" if !text.trim().is_empty() => {
                    blocks.push(("thinking".to_string(), text.to_string()))
                }
                "tool_call" => {
                    blocks.push(("tool_use".to_string(), format_tool_use(&pi_tool_as_tool_use(block))));
                    let result = pi_tool_result_text(block);
                    if !result.trim().is_empty() {
                        blocks.push((
                            "tool_result".to_string(),
                            format_tool_result(&serde_json::json!({ "content": result })),
                        ));
                    }
                }
                _ => {}
            }
        }
        if blocks.is_empty() {
            continue;
        }
        if created_at.is_none() {
            created_at = ts.clone();
        }
        if ts.is_some() {
            updated_at = ts.clone();
        }
        for (i, (kind, text)) in blocks.into_iter().enumerate() {
            let sender = match kind.as_str() {
                "tool_use" | "tool_result" | "thinking" => "assistant".to_string(),
                _ if role == "user" => "human".to_string(),
                _ => "assistant".to_string(),
            };
            let msg_id = turn_id
                .clone()
                .map(|u| format!("{u}_{i}"))
                .unwrap_or_else(|| format!("{session_id}_{}", messages.len()));
            let model = if sender == "assistant" { turn_model.clone() } else { None };
            messages.push(NormalizedMessage {
                id: msg_id,
                sender,
                text,
                created_at: ts.clone(),
                kind,
                model,
            });
        }
    }

    if messages.is_empty() {
        return None;
    }

    let meta = path.parent().and_then(|dir| pi_session_meta(dir, &session_id));
    // Pi keeps deleted sessions' transcripts around; mirror what it shows.
    if meta.as_ref().is_some_and(|m| m.deleted) {
        return None;
    }
    let (pi_title, cwd) = meta.map(|m| (m.title, m.cwd)).unwrap_or((None, None));

    let first_user = messages
        .iter()
        .find(|m| m.sender == "human")
        .map(|m| m.text.as_str());
    let title = build_title(cwd.as_deref(), pi_title.as_deref().or(first_user));

    Some(NormalizedConversation {
        id: format!("pi:{session_id}"),
        platform: "pi".to_string(),
        title,
        summary: cwd.clone().unwrap_or_default(),
        cwd: cwd.unwrap_or_default(),
        source_path: path.to_string_lossy().into_owned(),
        url: String::new(),
        created_at,
        updated_at,
        messages,
    })
}

// ─── DeepSeek Harness (~/.dsh/sessions/<project>/<session>/session.v4.jsonl.zstd) ─

/// DeepSeek Harness stamps every event with epoch milliseconds.
fn dsh_time(value: &Value) -> Option<String> {
    let ms = value.get("time").and_then(Value::as_i64)?;
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// DeepSeek Harness names its tools in lowercase and passes `arguments` as a
/// JSON string; reshape a call into the Claude Code `tool_use` form so
/// bash/edit/write render through the same `format_tool_use` as theirs.
fn dsh_tool_as_tool_use(part: &Value) -> Value {
    let name = part.get("name").and_then(Value::as_str).unwrap_or("tool");
    let input = part
        .get("arguments")
        .and_then(Value::as_str)
        .and_then(|a| serde_json::from_str::<Value>(a).ok())
        .unwrap_or(Value::Null);
    let name = match name {
        "bash" => "Bash",
        "edit" => "Edit",
        "write" => "Write",
        "read" => "Read",
        other => other,
    };
    serde_json::json!({ "name": name, "input": input })
}

fn dsh_text_parts(content: Option<&Value>) -> String {
    content
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn parse_deepseek_harness_session(path: &Path) -> Option<NormalizedConversation> {
    let file = File::open(path).ok()?;
    // The session being worked on is appended to live, so its last zstd frame
    // can be incomplete — reading just stops at the last whole line.
    let decoder = zstd::stream::read::Decoder::new(file).ok()?;
    let reader = BufReader::new(decoder);

    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut dsh_title: Option<String> = None;
    let mut model: Option<String> = None;
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;

    for line in reader.lines().map_while(Result::ok) {
        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
        let data = value.get("data");

        match ty {
            "session" => {
                // A subagent writes its own session file (tagged with the
                // parent it ran for); the parent's tool result already carries
                // what it reported back, so it isn't imported on its own.
                if value.get("delegationDepth").and_then(Value::as_i64).unwrap_or(0) > 0 {
                    return None;
                }
                session_id = value.get("id").and_then(Value::as_str).map(String::from);
                cwd = value.get("cwd").and_then(Value::as_str).map(String::from);
                created_at = value
                    .get("createdAt")
                    .and_then(Value::as_i64)
                    .and_then(chrono::DateTime::from_timestamp_millis)
                    .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
                continue;
            }
            // Later titles supersede earlier ones (a fallback snippet first,
            // then the LLM-written one).
            "session/title" => {
                dsh_title = data
                    .and_then(|d| d.get("title"))
                    .and_then(Value::as_str)
                    .filter(|t| !t.trim().is_empty())
                    .map(String::from);
                continue;
            }
            // The model is set per request, not on the reply it produced.
            "request/header" => {
                if let Some(m) = data
                    .and_then(|d| d.pointer("/header/config/model"))
                    .and_then(Value::as_str)
                {
                    model = Some(m.to_string());
                }
                continue;
            }
            _ => {}
        }

        let ts = dsh_time(&value);
        let seq = value.get("seq").and_then(Value::as_i64).unwrap_or(messages.len() as i64);
        let mut blocks: Vec<(String, String)> = Vec::new();
        let sender: &str;
        match ty {
            "user/message" => {
                // Only what the human typed: the harness also injects system
                // reminders, time context, skill catalogs, … as user-role
                // messages, each tagged with its own `source.kind`.
                let kind = data.and_then(|d| d.pointer("/source/kind")).and_then(Value::as_str);
                if kind != Some("user") {
                    continue;
                }
                let text = dsh_text_parts(data.and_then(|d| d.get("content")));
                if !text.trim().is_empty() {
                    blocks.push(("text".to_string(), text));
                }
                sender = "human";
            }
            "assistant/message" => {
                let parts = data.and_then(|d| d.pointer("/message/content")).and_then(Value::as_array);
                for part in parts.into_iter().flatten() {
                    let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                    match part.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" if !text.trim().is_empty() => blocks.push(("text".to_string(), text.to_string())),
                        "reasoning" if !text.trim().is_empty() => {
                            blocks.push(("thinking".to_string(), text.to_string()))
                        }
                        "tool-call" => {
                            blocks.push(("tool_use".to_string(), format_tool_use(&dsh_tool_as_tool_use(part))))
                        }
                        _ => {}
                    }
                }
                sender = "assistant";
            }
            "tool/result" => {
                let text = dsh_text_parts(data.and_then(|d| d.pointer("/message/content")));
                if !text.trim().is_empty() {
                    blocks.push((
                        "tool_result".to_string(),
                        format_tool_result(&serde_json::json!({ "content": text })),
                    ));
                }
                sender = "assistant";
            }
            _ => continue,
        }
        if blocks.is_empty() {
            continue;
        }
        if created_at.is_none() {
            created_at = ts.clone();
        }
        if ts.is_some() {
            updated_at = ts.clone();
        }
        let sid = session_id.as_deref().unwrap_or("dsh");
        for (i, (kind, text)) in blocks.into_iter().enumerate() {
            messages.push(NormalizedMessage {
                id: format!("{sid}_{seq}_{i}"),
                sender: sender.to_string(),
                text,
                created_at: ts.clone(),
                kind,
                model: if sender == "assistant" { model.clone() } else { None },
            });
        }
    }

    let session_id = session_id?;
    if messages.is_empty() {
        return None;
    }

    let first_user = messages
        .iter()
        .find(|m| m.sender == "human")
        .map(|m| m.text.as_str());
    let title = build_title(cwd.as_deref(), dsh_title.as_deref().or(first_user));

    Some(NormalizedConversation {
        id: format!("dsh:{session_id}"),
        platform: "deepseek-harness".to_string(),
        title,
        summary: cwd.clone().unwrap_or_default(),
        cwd: cwd.unwrap_or_default(),
        source_path: path.to_string_lossy().into_owned(),
        url: String::new(),
        created_at,
        updated_at,
        messages,
    })
}

#[cfg(test)]
mod dsh_tests {
    use super::*;

    fn write_session(dir: &Path, lines: &[&str]) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("session.v4.jsonl.zstd");
        let raw = lines.join("\n") + "\n";
        std::fs::write(&path, zstd::stream::encode_all(raw.as_bytes(), 0).unwrap()).unwrap();
        path
    }

    #[test]
    fn deepseek_harness_keeps_human_turns_and_agent_work_but_not_injected_context() {
        let dir = std::env::temp_dir().join(format!("dsh_test_{}", std::process::id()));
        let path = write_session(&dir.join("s1"), &[
            r#"{"type":"session","version":4,"id":"session-abc","createdAt":1794932926000,"cwd":"/Users/dev/proj","isSeeded":false,"delegationDepth":0}"#,
            r#"{"type":"request/header","seq":1,"time":1794932926001,"data":{"header":{"config":{"provider":"deepseek-official","model":"deepseek-v4-pro"}}}}"#,
            r#"{"type":"user/message","seq":2,"time":1794932926002,"data":{"content":[{"type":"text","text":"fix the build"}],"source":{"kind":"user"},"role":"user"}}"#,
            r#"{"type":"user/message","seq":3,"time":1794932926003,"data":{"content":[{"type":"text","text":"<system-reminder>cwd</system-reminder>"}],"source":{"kind":"runtime-context"},"role":"user"}}"#,
            r#"{"type":"session/title","seq":4,"time":1794932926004,"data":{"title":"fix the b"}}"#,
            r#"{"type":"session/title","seq":5,"time":1794932926005,"data":{"title":"Fix the build"}}"#,
            r#"{"type":"assistant/message","seq":6,"time":1794932926006,"data":{"turn":1,"step":1,"message":{"role":"assistant","content":[{"type":"reasoning","text":"look first"},{"type":"text","text":"Checking."},{"type":"tool-call","id":"c1","name":"bash","arguments":"{\"command\":\"cargo build\"}"}]}}}"#,
            r#"{"type":"tool/result","seq":7,"time":1794932926007,"data":{"message":{"role":"tool","toolCallId":"c1","content":[{"type":"text","text":"ok"}]}}}"#,
        ]);
        let conv = parse_deepseek_harness_session(&path).expect("should parse");
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(conv.id, "dsh:session-abc");
        assert_eq!(conv.platform, "deepseek-harness");
        assert_eq!(conv.cwd, "/Users/dev/proj");
        assert_eq!(conv.title, "proj · Fix the build");
        let kinds: Vec<_> = conv.messages.iter().map(|m| (m.sender.as_str(), m.kind.as_str())).collect();
        assert_eq!(kinds, vec![
            ("human", "text"),
            ("assistant", "thinking"),
            ("assistant", "text"),
            ("assistant", "tool_use"),
            ("assistant", "tool_result"),
        ]);
        assert!(conv.messages[3].text.contains("```bash\ncargo build"), "got: {}", conv.messages[3].text);
        assert_eq!(conv.messages[2].model.as_deref(), Some("deepseek-v4-pro"));
        assert_eq!(conv.messages[0].model, None);
    }

    #[test]
    fn deepseek_harness_subagent_sessions_are_not_imported_separately() {
        let dir = std::env::temp_dir().join(format!("dsh_sub_test_{}", std::process::id()));
        let path = write_session(&dir.join("s2"), &[
            r#"{"type":"session","version":4,"id":"sub-1","createdAt":1794932926000,"cwd":"/p","isSeeded":false,"delegationDepth":1,"origin":"subagent","parentSession":"session-abc"}"#,
            r#"{"type":"user/message","seq":1,"time":1794932926001,"data":{"content":[{"type":"text","text":"do it"}],"source":{"kind":"user"},"role":"user"}}"#,
        ]);
        let conv = parse_deepseek_harness_session(&path);
        std::fs::remove_dir_all(&dir).ok();
        assert!(conv.is_none());
    }
}

#[cfg(test)]
mod pi_tests {
    use super::*;
    use std::io::Write;

    fn write_session(dir: &Path, id: &str) -> PathBuf {
        let path = dir.join(format!("{id}.jsonl"));
        let mut f = File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"session","schema":1,"sessionId":"{id}","createdAt":"2026-10-01T00:00:00Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","id":"u1","role":"user","blocks":[{{"type":"text","text":"fix the build"}}],"meta":{{}},"createdAt":"2026-10-01T00:00:01Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","id":"s1","role":"system","blocks":[{{"type":"text","text":"sys"}}],"meta":{{}},"createdAt":"2026-10-01T00:00:01Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","id":"a1","role":"assistant","blocks":[{{"type":"thinking","text":"hmm"}},{{"type":"text","text":"Running it."}}],"meta":{{"modelId":"gpt-6"}},"createdAt":"2026-10-01T00:00:02Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","id":"t1","role":"tool","toolName":"Bash","blocks":[{{"type":"tool_call","name":"Bash","args":{{"command":"make"}},"result":{{"content":[{{"type":"text","text":"ok"}}]}}}}],"meta":{{}},"createdAt":"2026-10-01T00:00:03Z"}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","id":"x1","role":"assistant","blocks":[{{"type":"text","text":"subagent chatter"}}],"meta":{{"parentToolCallId":"call_1"}},"createdAt":"2026-10-01T00:00:04Z"}}"#).unwrap();
        path
    }

    #[test]
    fn pi_session_keeps_turns_and_tool_calls_but_not_system_or_subagent_turns() {
        let dir = std::env::temp_dir().join(format!("pi_parse_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = write_session(&dir, "sess-1");

        let conv = parse_pi_session(&path).expect("should parse");
        assert_eq!(conv.id, "pi:sess-1");
        let kinds: Vec<(&str, &str)> =
            conv.messages.iter().map(|m| (m.sender.as_str(), m.kind.as_str())).collect();
        assert_eq!(
            kinds,
            vec![
                ("human", "text"),
                ("assistant", "thinking"),
                ("assistant", "text"),
                ("assistant", "tool_use"),
                ("assistant", "tool_result"),
            ]
        );
        assert!(conv.messages[3].text.contains("make"));
        assert_eq!(conv.messages[2].model.as_deref(), Some("gpt-6"));
        assert_eq!(conv.created_at.as_deref(), Some("2026-10-01T00:00:00Z"));
        assert!(conv.title.contains("fix the build"), "no pi.sqlite → title from first user turn");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_title_and_project_come_from_pi_sqlite_and_deleted_sessions_are_skipped() {
        let root = std::env::temp_dir().join(format!("pi_meta_test_{}", std::process::id()));
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let db = Connection::open(root.join("pi.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, path TEXT, name TEXT);
             CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT, project_id INTEGER,
                                    deleted_at INTEGER, title_source TEXT);
             INSERT INTO projects VALUES (1, '/Users/dev/findmoney', 'findmoney');
             INSERT INTO sessions VALUES ('named', 'Mining setup', 1, NULL, 'manual');
             INSERT INTO sessions VALUES ('placeholder', '新建任务', 1, NULL, 'default');
             INSERT INTO sessions VALUES ('gone', 'Old', 1, 1700000000000, 'manual');",
        )
        .unwrap();
        drop(db);

        let named = parse_pi_session(&write_session(&sessions, "named")).unwrap();
        assert_eq!(named.cwd, "/Users/dev/findmoney");
        assert_eq!(named.title, "findmoney · Mining setup");

        let placeholder = parse_pi_session(&write_session(&sessions, "placeholder")).unwrap();
        assert_eq!(placeholder.title, "findmoney · fix the build");

        assert!(parse_pi_session(&write_session(&sessions, "gone")).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod meta_sender_tests {
    use super::*;
    use std::io::Write;

    /// A resumed Codex session writes a second `session_meta` describing the
    /// session it forked from. Every file resumed off the same parent carries
    /// that same parent id, so keeping the last one made them all collide:
    /// on real data 74 sessions collapsed into 31 stored conversations, 43
    /// were lost outright, and each rescan swapped which one survived.
    #[test]
    fn a_resumed_codex_session_keeps_its_own_id_not_its_parents() {
        let dir = std::env::temp_dir().join(format!("codex_resume_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout-2026-01-01T00-00-00-child-session.jsonl");
        let mut f = File::create(&path).unwrap();
        // This file's own identity comes first...
        writeln!(
            f,
            r#"{{"type":"session_meta","timestamp":"2026-01-01T00:00:00Z","payload":{{"id":"child-session","cwd":"/tmp/child"}}}}"#
        ).unwrap();
        writeln!(
            f,
            r#"{{"type":"response_item","timestamp":"2026-01-01T00:00:01Z","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"hello"}}]}}}}"#
        ).unwrap();
        // ...and the parent it was resumed from comes after.
        writeln!(
            f,
            r#"{{"type":"session_meta","timestamp":"2026-01-01T00:00:02Z","payload":{{"id":"parent-session","cwd":"/tmp/parent"}}}}"#
        ).unwrap();
        drop(f);

        let conv = parse_codex_session(&path).expect("should parse");
        assert_eq!(conv.id, "codex:child-session", "the parent id would collide with its siblings");
        assert_eq!(conv.cwd, "/tmp/child", "cwd must describe this session, not the parent");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Reproduces the real-world case reported against a `reg-factory` Claude
    /// Code session: CLI-injected local-command output/caveats/`/model`
    /// echoes ride on `role: "user"` turns in the JSONL. They must be tagged
    /// "meta" — not "human" — so they don't pollute ConversationDetail's
    /// right-panel "user inputs" nav or get picked as the conversation title.
    #[test]
    fn claude_code_synthetic_user_turns_are_tagged_meta_not_human() {
        let dir = std::env::temp_dir().join(format!("cc_meta_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"type":"user","cwd":"/tmp/reg-factory","timestamp":"2026-01-01T00:00:00Z","uuid":"u1","message":{{"content":"python check_port_countries.py --host 192.168.77.11"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","timestamp":"2026-01-01T00:00:01Z","uuid":"a1","message":{{"content":"Let me check that."}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","timestamp":"2026-01-01T00:00:02Z","uuid":"u2","message":{{"content":"<local-command-stdout>Set model to Sonnet 5</local-command-stdout>"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","timestamp":"2026-01-01T00:00:03Z","uuid":"u3","message":{{"content":"<command-name>/model</command-name> <command-message>model</command-message> <command-args></command-args>"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","timestamp":"2026-01-01T00:00:04Z","uuid":"u4","message":{{"content":"这个probe_failed什么意思？"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"user","timestamp":"2026-01-01T00:00:05Z","uuid":"u5","message":{{"content":"<pasted_content id=\"052e\">\nerror log\n</pasted_content id=\"052e\">\n\n看下这个报错"}}}}"#
        )
        .unwrap();
        drop(f);

        let conv = parse_claude_code_session(&path).expect("should parse");
        let senders: Vec<&str> = conv.messages.iter().map(|m| m.sender.as_str()).collect();
        assert_eq!(
            senders,
            vec!["human", "assistant", "meta", "meta", "human", "human"],
            "CLI-injected wrapper turns must be tagged meta, real prose stays human"
        );

        // Title generation must skip the meta turns and pick the real first
        // human message, not the local-command-stdout content.
        assert!(
            conv.title.contains("python check_port_countries.py") || conv.title.contains("reg-factory"),
            "title should be built from the real human turn, got: {}",
            conv.title
        );
        assert!(
            !conv.title.contains("local-command-stdout") && !conv.title.contains("Set model"),
            "title must not be built from synthetic CLI content, got: {}",
            conv.title
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod model_capture_tests {
    use super::*;
    use std::io::Write;

    /// A session can switch models mid-way (`/model`, or a subagent running on
    /// a different one), so the model is read per assistant turn — not once for
    /// the file — and human/meta turns carry none.
    #[test]
    fn claude_code_records_the_model_of_each_assistant_turn() {
        let dir = std::env::temp_dir().join(format!("cc_model_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"type":"user","cwd":"/tmp/proj","timestamp":"2026-01-01T00:00:00Z","uuid":"u1","message":{{"content":"hi"}}}}"#
        ).unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","timestamp":"2026-01-01T00:00:01Z","uuid":"a1","message":{{"model":"claude-sonnet-4-6","content":"hello"}}}}"#
        ).unwrap();
        writeln!(
            f,
            r#"{{"type":"assistant","timestamp":"2026-01-01T00:00:02Z","uuid":"a2","message":{{"model":"claude-opus-5","content":"switched"}}}}"#
        ).unwrap();
        drop(f);

        let conv = parse_claude_code_session(&path).expect("should parse");
        let models: Vec<Option<&str>> = conv.messages.iter().map(|m| m.model.as_deref()).collect();
        assert_eq!(
            models,
            vec![None, Some("claude-sonnet-4-6"), Some("claude-opus-5")],
            "each assistant turn keeps its own model; the human turn has none"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Codex puts the model on the `turn_context` envelope rather than on the
    /// message, and re-emits it when it changes — it has to be carried forward
    /// onto the assistant turns that follow.
    #[test]
    fn codex_carries_the_turn_context_model_onto_following_turns() {
        let dir = std::env::temp_dir().join(format!("codex_model_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout-test.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(
            f,
            r#"{{"type":"session_meta","timestamp":"2026-01-01T00:00:00Z","payload":{{"id":"s1","cwd":"/tmp/proj"}}}}"#
        ).unwrap();
        writeln!(
            f,
            r#"{{"type":"turn_context","timestamp":"2026-01-01T00:00:01Z","payload":{{"model":"gpt-5.6-sol"}}}}"#
        ).unwrap();
        writeln!(
            f,
            r#"{{"type":"response_item","timestamp":"2026-01-01T00:00:02Z","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"hi"}}]}}}}"#
        ).unwrap();
        writeln!(
            f,
            r#"{{"type":"response_item","timestamp":"2026-01-01T00:00:03Z","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"hello"}}]}}}}"#
        ).unwrap();
        drop(f);

        let conv = parse_codex_session(&path).expect("should parse");
        let models: Vec<Option<&str>> = conv.messages.iter().map(|m| m.model.as_deref()).collect();
        assert_eq!(models, vec![None, Some("gpt-5.6-sol")]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
