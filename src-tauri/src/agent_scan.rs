// Proactively discover conversation histories written by local coding agents
// (Claude Code, Codex CLI, Pi Desktop, DeepSeek Harness) and import them into the same conversation store the
// ZIP importer feeds. Reading is on-demand: nothing is imported until the user
// confirms in the UI. We only pull natural-language user/assistant turns —
// tool calls, thinking blocks, and instruction wrappers are skipped so the
// stored transcript stays readable and the FTS index stays clean.

use crate::import::{persist_conversations, ProgressFn};
use crate::models::{ImportSummary, NormalizedConversation, NormalizedMessage, TokenUsage};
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

pub(crate) struct ToolDef {
    pub(crate) tool: &'static str,
    pub(crate) label: &'static str,
    pub(crate) dir: fn() -> Option<PathBuf>,
    /// File-name suffix that marks a session transcript under `dir`. Several
    /// alternatives may be given separated by `|` (".json|.jsonl").
    pub(crate) file_suffix: &'static str,
    pub(crate) parse: fn(&Path) -> Option<NormalizedConversation>,
    /// Further directories derived from the main one (Codex keeps archived
    /// rollouts in a sibling folder).
    pub(crate) extra_dirs: fn(&Path) -> Vec<PathBuf>,
    /// For tools that keep many sessions in one store (OpenCode's SQLite
    /// database): read every session under `dir` at once. When set, `parse`
    /// and `file_suffix` are unused, and the sessions are re-read on every
    /// scan — they have no per-file fingerprint and are never pruned.
    pub(crate) multi: Option<fn(&Path) -> Vec<NormalizedConversation>>,
}

pub(crate) fn no_extra_dirs(_: &Path) -> Vec<PathBuf> {
    Vec::new()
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

pub(crate) fn tool_defs() -> Vec<ToolDef> {
    let mut defs = vec![
        ToolDef {
            tool: "claude-code",
            label: "Claude Code",
            dir: claude_code_dir,
            file_suffix: ".jsonl",
            parse: parse_claude_code_session,
            extra_dirs: no_extra_dirs,
            multi: None,
        },
        ToolDef {
            tool: "codex",
            label: "Codex",
            dir: codex_dir,
            file_suffix: ".jsonl",
            parse: parse_codex_session,
            extra_dirs: codex_extra_dirs,
            multi: None,
        },
        ToolDef {
            tool: "pi",
            label: "Pi Desktop",
            dir: pi_desktop_dir,
            file_suffix: ".jsonl",
            parse: parse_pi_session,
            extra_dirs: no_extra_dirs,
            multi: None,
        },
        ToolDef {
            tool: "deepseek-harness",
            label: "DeepSeek Harness",
            dir: deepseek_harness_dir,
            file_suffix: ".jsonl.zstd",
            parse: parse_deepseek_harness_session,
            extra_dirs: no_extra_dirs,
            multi: None,
        },
    ];
    defs.extend(crate::agents_more::tool_defs());
    defs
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
        } else if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| suffix.split('|').any(|s| n.ends_with(s)))
        {
            out.push(path);
        }
    }
}

/// Every transcript a tool keeps: its main directory plus any derived ones.
fn tool_files(def: &ToolDef, dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_session_files(dir, def.file_suffix, &mut files);
    for extra in (def.extra_dirs)(dir) {
        collect_session_files(&extra, def.file_suffix, &mut files);
    }
    files
}

/// Scan every known tool's directory (default path, or the caller-supplied
/// override) and report what each holds. Always returns one entry per known
/// tool — including ones that are empty, missing, or unreadable — so the UI
/// can offer a manual folder picker for exactly the tools that need it.
/// Unchanged files are counted from the archive (`state`, from the last
/// scan) instead of being parsed again; the rest are parsed on every core.
pub fn scan_agent_sources(overrides: &HashMap<String, String>, state: Option<&ScanState>) -> Vec<AgentSource> {
    let mut sources = Vec::new();
    let mut jobs: Vec<(fn(&Path) -> Option<NormalizedConversation>, PathBuf)> = Vec::new();
    // Index into `sources` for each job.
    let mut job_source: Vec<usize> = Vec::new();
    for def in tool_defs() {
        let dir = resolve_dir(&def, overrides);
        let accessible = dir.as_deref().map(is_readable_dir).unwrap_or(false);

        let mut session_count = 0usize;
        let mut message_count = 0usize;
        if accessible && def.multi.is_some() {
            for conv in (def.multi.unwrap())(dir.as_deref().unwrap()) {
                if !conv.messages.is_empty() {
                    session_count += 1;
                    message_count += conv.messages.len();
                }
            }
        } else if accessible {
            for path in tool_files(&def, dir.as_deref().unwrap()) {
                let known = state.and_then(|st| {
                    let (mtime, size) = fingerprint(&path)?;
                    match st.unchanged(&path.to_string_lossy(), mtime, size)? {
                        None => Some(None),
                        Some(id) => st.existing.get(id).map(|n| Some(*n)),
                    }
                });
                match known {
                    Some(None) => {}
                    Some(Some(n)) => {
                        session_count += 1;
                        message_count += n as usize;
                    }
                    None => {
                        jobs.push((def.parse, path));
                        job_source.push(sources.len());
                    }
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
    for (i, conv) in parse_parallel(&jobs, None).into_iter().enumerate() {
        if let Some(c) = conv {
            let src = &mut sources[job_source[i]];
            src.session_count += 1;
            src.message_count += c.messages.len();
        }
    }
    sources
}

fn is_readable_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok()
}

/// Bump when a parser changes what it extracts from an unchanged file, so the
/// next scan re-reads every transcript instead of trusting the fingerprints.
/// Messages written per transaction during a scan (see import_agent_sessions).
const WRITE_MESSAGE_BUDGET: usize = 2_000;

const PARSER_VERSION: i64 = 3;

/// Platforms produced by this module — the only conversations a scan may
/// prune or skip on a user's behalf.
pub(crate) const AGENT_PLATFORMS: &[&str] = &[
    "claude-code",
    "codex",
    "pi",
    "deepseek-harness",
    "opencode",
    "gemini",
    "copilot",
    "qoder",
    "antigravity",
];

fn fingerprint(path: &Path) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    Some((mtime, meta.len() as i64))
}

pub struct ScanState {
    /// path → (mtime_ms, size, parser_version, conversation_id)
    files: HashMap<String, (i64, i64, i64, Option<String>)>,
    /// conversation id → message count, for every conversation in the archive.
    existing: HashMap<String, i64>,
    excluded: std::collections::HashSet<String>,
}

impl ScanState {
    /// The file's conversation as of the last scan, when the file hasn't
    /// changed since: `Some(None)` = it held no session, `Some(Some(id))` = it
    /// is still archived (or deliberately deleted). `None` = must be read.
    fn unchanged(&self, key: &str, mtime: i64, size: i64) -> Option<Option<&str>> {
        let (m, s, v, conv_id) = self.files.get(key)?;
        if *m != mtime || *s != size || *v != PARSER_VERSION {
            return None;
        }
        match conv_id {
            None => Some(None),
            Some(id) if self.existing.contains_key(id) || self.excluded.contains(id) => Some(Some(id.as_str())),
            Some(_) => None,
        }
    }
}

/// Parse `files` on every core. `on_progress` is called from this thread
/// while the workers run.
fn parse_parallel(
    jobs: &[(fn(&Path) -> Option<NormalizedConversation>, PathBuf)],
    on_progress: Option<ProgressFn>,
) -> Vec<Option<NormalizedConversation>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<NormalizedConversation>>> = Mutex::new((0..jobs.len()).map(|_| None).collect());
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(jobs.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some((parse, path)) = jobs.get(i) else { break };
                let conv = parse(path).filter(|c| !c.messages.is_empty());
                if let Ok(mut r) = results.lock() {
                    r[i] = conv;
                }
                done.fetch_add(1, Ordering::Relaxed);
            });
        }
        if let Some(cb) = on_progress {
            loop {
                let d = done.load(Ordering::Relaxed);
                cb("parse", d, jobs.len());
                if d >= jobs.len() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
        }
    });
    results.into_inner().unwrap_or_default()
}

pub fn load_scan_state(conn: &Connection) -> Result<ScanState, String> {
    let e = |e: rusqlite::Error| e.to_string();
    let mut files = HashMap::new();
    let mut stmt = conn
        .prepare("SELECT path, mtime_ms, size, parser_version, conversation_id FROM source_files")
        .map_err(e)?;
    let mut rows = stmt.query([]).map_err(e)?;
    while let Some(r) = rows.next().map_err(e)? {
        files.insert(r.get(0).map_err(e)?, (r.get(1).map_err(e)?, r.get(2).map_err(e)?, r.get(3).map_err(e)?, r.get(4).map_err(e)?));
    }
    let ids = |sql: &str| -> Result<std::collections::HashSet<String>, String> {
        let mut stmt = conn.prepare(sql).map_err(e)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)
    };
    let mut existing = HashMap::new();
    let mut stmt = conn.prepare("SELECT id, message_count FROM conversations").map_err(e)?;
    let mut rows = stmt.query([]).map_err(e)?;
    while let Some(r) = rows.next().map_err(e)? {
        existing.insert(r.get(0).map_err(e)?, r.get(1).map_err(e)?);
    }
    Ok(ScanState { files, existing, excluded: ids("SELECT id FROM excluded_conversations")? })
}

/// Parse + persist sessions for the requested tools. `tools` is a list of
/// `AgentSource.tool` ids; an empty list imports every supported tool.
/// `overrides` mirrors `scan_agent_sources` — same session-only directory
/// overrides picked via the manual folder picker.
///
/// Incremental: a transcript whose size and mtime match the last scan (and
/// whose conversation is still in the archive) is not opened again. Parsing
/// happens without the database lock, so the UI stays usable during a scan;
/// the lock is held only to read fingerprints and to write the results.
///
/// `manual` is an explicit import from the scan dialog: it also brings back
/// sessions the user had deleted from the archive (re-reading their files).
/// Automatic sync leaves those deleted. Files that need reading are parsed
/// on every core.
pub fn import_agent_sessions(
    db: &std::sync::Mutex<Connection>,
    tools: &[String],
    overrides: &HashMap<String, String>,
    batch_id: &str,
    on_progress: Option<ProgressFn>,
    manual: bool,
) -> Result<ImportSummary, String> {
    let want = |t: &str| tools.is_empty() || tools.iter().any(|x| x == t);
    let state = {
        let conn = db.lock().map_err(|e| e.to_string())?;
        load_scan_state(&conn)?
    };

    // (path, mtime, size, id of the conversation it parsed to)
    let mut parsed: Vec<(String, i64, i64, Option<String>)> = Vec::new();
    let mut jobs: Vec<(fn(&Path) -> Option<NormalizedConversation>, PathBuf)> = Vec::new();
    let mut job_meta: Vec<(String, i64, i64, &'static str)> = Vec::new();
    let mut unchanged = 0i64;
    let mut tools_used: Vec<&str> = Vec::new();
    // Sessions from multi-session stores: no per-file bookkeeping.
    let mut whole_store: Vec<NormalizedConversation> = Vec::new();

    for def in tool_defs() {
        if !want(def.tool) {
            continue;
        }
        let Some(dir) = resolve_dir(&def, overrides) else { continue };
        if !is_readable_dir(&dir) {
            continue;
        }
        if let Some(multi) = def.multi {
            let convs: Vec<NormalizedConversation> =
                multi(&dir).into_iter().filter(|c| !c.messages.is_empty()).collect();
            if !convs.is_empty() {
                tools_used.push(def.tool);
            }
            whole_store.extend(convs);
            continue;
        }
        for path in tool_files(&def, &dir) {
            let Some((mtime, size)) = fingerprint(&path) else { continue };
            let key = path.to_string_lossy().into_owned();
            match state.unchanged(&key, mtime, size) {
                // A manual import is how a deleted session comes back, so
                // those are read again; everything else unchanged is skipped.
                Some(Some(id)) if manual && state.excluded.contains(id) => {}
                Some(_) => {
                    unchanged += 1;
                    continue;
                }
                None => {}
            }
            jobs.push((def.parse, path));
            job_meta.push((key, mtime, size, def.tool));
        }
    }

    let results = parse_parallel(&jobs, on_progress);
    let mut conversations: Vec<NormalizedConversation> = Vec::new();
    for ((key, mtime, size, tool), conv) in job_meta.into_iter().zip(results) {
        if conv.is_some() && !tools_used.contains(&tool) {
            tools_used.push(tool);
        }
        parsed.push((key, mtime, size, conv.as_ref().map(|c| c.id.clone())));
        if let Some(c) = conv {
            conversations.push(c);
        }
    }
    conversations.extend(whole_store);
    conversations.retain(|c| manual || !state.excluded.contains(&c.id));
    let total = conversations.len() as i64 + unchanged;
    let now = chrono::Utc::now().to_rfc3339();

    // Written in slices, each its own transaction, releasing the lock in
    // between: indexing tens of thousands of messages (the first scan after
    // an upgrade) would otherwise freeze every other command for a minute.
    let (mut added, mut updated, mut skipped) = (0i64, 0i64, 0i64);
    let mut slice_start = 0;
    while slice_start < conversations.len() {
        let mut end = slice_start;
        let mut budget = 0usize;
        while end < conversations.len() && (end == slice_start || budget + conversations[end].messages.len() <= WRITE_MESSAGE_BUDGET) {
            budget += conversations[end].messages.len();
            end += 1;
        }
        let mut conn = db.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        let (a, u, s) = persist_conversations(&tx, &conversations[slice_start..end], batch_id, &now, on_progress)?;
        tx.commit().map_err(|e| e.to_string())?;
        added += a;
        updated += u;
        skipped += s;
        slice_start = end;
    }

    let mut conn = db.lock().map_err(|e| e.to_string())?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    {
        let e = |e: rusqlite::Error| e.to_string();
        if manual {
            for c in &conversations {
                tx.execute("DELETE FROM excluded_conversations WHERE id = ?1", [&c.id]).map_err(e)?;
            }
        }
        // A file that still exists but no longer yields a session (a subagent
        // transcript imported before those were recognised) takes its old
        // conversation with it. A file that was *removed* from disk keeps its
        // conversation — keeping history the agent pruned is the point.
        let mut prune = tx
            .prepare(&format!(
                "SELECT id FROM conversations WHERE source_path = ?1 AND platform IN ({})",
                AGENT_PLATFORMS.iter().map(|p| format!("'{p}'")).collect::<Vec<_>>().join(",")
            ))
            .map_err(e)?;
        // Subagent transcripts imported by older versions whose files are
        // gone. Claude session ids are UUIDs, so this prefix is only them.
        let orphans: Vec<String> = tx
            .prepare("SELECT id FROM conversations WHERE id LIKE 'cc:agent-%'")
            .map_err(e)?
            .query_map([], |r| r.get(0))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        for id in orphans {
            crate::commands::delete_conversation_rows(&tx, &id)?;
        }
        let mut upsert = tx
            .prepare(
                "INSERT INTO source_files (path, mtime_ms, size, parser_version, conversation_id)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(path) DO UPDATE SET mtime_ms = excluded.mtime_ms, size = excluded.size,
                    parser_version = excluded.parser_version, conversation_id = excluded.conversation_id",
            )
            .map_err(e)?;
        for (path, mtime, size, conv) in &parsed {
            if conv.is_none() {
                let stale: Vec<String> = prune
                    .query_map([path], |r| r.get(0))
                    .map_err(e)?
                    .collect::<Result<_, _>>()
                    .map_err(e)?;
                for id in stale {
                    crate::commands::delete_conversation_rows(&tx, &id)?;
                }
            }
            upsert.execute(rusqlite::params![path, mtime, size, PARSER_VERSION, conv]).map_err(e)?;
        }
    }

    let platform = if tools_used.len() == 1 {
        tools_used[0].to_string()
    } else {
        "agent".to_string()
    };
    // Only scans that changed something go into the import history; autosync
    // runs every few minutes and most of its runs find nothing new.
    if added + updated > 0 {
        tx.execute(
            "INSERT INTO import_batches (id, source_file, platform, imported_at, added_count, updated_count, skipped_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![batch_id, "local-agent-scan", platform, now, added, updated, skipped + unchanged],
        )
        .map_err(|e| e.to_string())?;
    }

    tx.commit().map_err(|e| e.to_string())?;

    Ok(ImportSummary {
        platform,
        added,
        updated,
        skipped: skipped + unchanged,
        total_in_file: total,
    })
}

// ─── Shared content extraction ───────────────────────────────────────────────

/// One content block of a turn, ready to become a stored message. `text` is
/// the rendered markdown (also what search indexes); `meta` is structured side
/// data the reader uses to group steps, pair calls with results and draw diffs.
pub(crate) struct Block {
    pub(crate) kind: &'static str,
    pub(crate) text: String,
    pub(crate) meta: Option<Value>,
}

impl Block {
    pub(crate) fn text(kind: &'static str, text: impl Into<String>) -> Self {
        Block { kind, text: text.into(), meta: None }
    }
    pub(crate) fn event(text: impl Into<String>, event: &str) -> Self {
        Block { kind: "text", text: text.into(), meta: Some(serde_json::json!({ "event": event })) }
    }
}

/// Longest string kept verbatim inside a tool call's stored input. Edit
/// old/new strings are what the diff view needs, so they get far more room
/// than incidental fields; anything past the cap is cut with a marker.
const INPUT_FIELD_CAP: usize = 4_000;
const DIFF_FIELD_CAP: usize = 60_000;

pub(crate) fn cap_str(s: &str, cap: usize) -> String {
    if s.len() <= cap {
        return s.to_string();
    }
    let mut end = cap;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…[truncated]", &s[..end])
}

/// Copy of a tool input that is safe to store as JSON next to every call:
/// Write's file body is dropped (it is already the message text) and other
/// long strings are capped.
fn trimmed_input(tool: &str, input: &Value) -> Value {
    fn walk(v: &Value, cap: usize) -> Value {
        match v {
            Value::String(s) => Value::String(cap_str(s, cap)),
            Value::Array(a) => Value::Array(a.iter().map(|x| walk(x, cap)).collect()),
            Value::Object(m) => Value::Object(m.iter().map(|(k, x)| (k.clone(), walk(x, cap))).collect()),
            other => other.clone(),
        }
    }
    match input {
        Value::Object(m) => {
            let mut out = serde_json::Map::new();
            for (k, v) in m {
                if tool == "Write" && k == "content" {
                    continue;
                }
                let cap = match (tool, k.as_str()) {
                    (_, "old_string" | "new_string" | "edits" | "patch") => DIFF_FIELD_CAP,
                    _ => INPUT_FIELD_CAP,
                };
                out.insert(k.clone(), walk(v, cap));
            }
            Value::Object(out)
        }
        Value::Null => Value::Object(Default::default()),
        other => walk(other, INPUT_FIELD_CAP),
    }
}

pub(crate) fn tool_use_block(name: &str, input: &Value, call_id: Option<&str>) -> Block {
    let mut meta = serde_json::json!({ "tool": name, "input": trimmed_input(name, input) });
    if let Some(id) = call_id.filter(|s| !s.is_empty()) {
        meta["callId"] = Value::String(id.to_string());
    }
    Block { kind: "tool_use", text: format_tool_use(name, input), meta: Some(meta) }
}

/// `images` are markdown image strings appended after the output block.
pub(crate) fn tool_result_block(output: &str, call_id: Option<&str>, is_error: bool, images: Vec<String>) -> Block {
    let mut text = if output.trim().is_empty() && !images.is_empty() {
        String::new()
    } else {
        format!("```\n{output}\n```")
    };
    for img in images {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&img);
    }
    let mut meta = serde_json::json!({});
    if let Some(id) = call_id.filter(|s| !s.is_empty()) {
        meta["callId"] = Value::String(id.to_string());
    }
    if is_error {
        meta["isError"] = Value::Bool(true);
    }
    Block { kind: "tool_result", text, meta: Some(meta) }
}

fn image_markdown(block: &Value) -> Option<String> {
    let source = block.get("source")?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return None;
    }
    let media_type = source.get("media_type").and_then(Value::as_str).unwrap_or("image/png");
    let data = source.get("data").and_then(Value::as_str).filter(|d| !d.is_empty())?;
    Some(format!("![](<data:{media_type};base64,{data}>)"))
}

/// Text and images of a tool result's `content`, which is either a plain
/// string or — for results that carry an image, a document or several parts —
/// an array of typed parts.
fn tool_result_parts(content: Option<&Value>) -> (String, Vec<String>) {
    match content {
        Some(Value::String(s)) => (s.clone(), Vec::new()),
        Some(Value::Array(items)) => {
            let mut texts = Vec::new();
            let mut images = Vec::new();
            for item in items {
                match item.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            texts.push(t.to_string());
                        }
                    }
                    "image" => images.extend(image_markdown(item)),
                    "tool_reference" => {
                        if let Some(n) = item.get("tool_name").and_then(Value::as_str) {
                            texts.push(format!("[tool: {n}]"));
                        }
                    }
                    "document" => texts.push("[document]".to_string()),
                    _ => {}
                }
            }
            (texts.join("\n"), images)
        }
        _ => (String::new(), Vec::new()),
    }
}

/// Pull every content block out of a message `content` field (string or array
/// of typed blocks). tool_use / tool_result / thinking are kept — tagged with
/// their kind so the frontend can filter which parts to show.
pub(crate) fn extract_blocks(content: &Value) -> Vec<Block> {
    match content {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                vec![]
            } else {
                vec![Block::text("text", t)]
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
                            out.push(Block::text("text", s));
                        }
                    }
                    "tool_use" => {
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let input = item.get("input").cloned().unwrap_or(Value::Null);
                        out.push(tool_use_block(name, &input, item.get("id").and_then(Value::as_str)));
                    }
                    "tool_result" => {
                        let (text, images) = tool_result_parts(item.get("content"));
                        out.push(tool_result_block(
                            &text,
                            item.get("tool_use_id").and_then(Value::as_str),
                            item.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                            images,
                        ));
                    }
                    "thinking" => {
                        let s = item.get("thinking").and_then(Value::as_str).unwrap_or("");
                        if !s.trim().is_empty() {
                            out.push(Block::text("thinking", s));
                        }
                    }
                    "image" => {
                        if let Some(md) = image_markdown(item) {
                            out.push(Block::text("text", md));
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

fn input_str<'a>(input: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| input.get(*k).and_then(Value::as_str))
        .unwrap_or("")
}

/// `- old` / `+ new` lines for one string replacement.
fn replacement_diff(old: &str, new: &str) -> String {
    let mut out = String::new();
    for l in old.lines() {
        out.push('-');
        out.push_str(l);
        out.push('\n');
    }
    for l in new.lines() {
        out.push('+');
        out.push_str(l);
        out.push('\n');
    }
    out
}

/// Render a tool call as markdown. Write becomes a code block (language from
/// the file extension), Edit/MultiEdit a diff, Bash a bash block, a patch a
/// diff block; everything else a one-line summary. The tool name + target are
/// kept as a language-neutral inline-code prefix; the localized category label
/// ("Tool call" / "工具调用") is rendered by the frontend from `kind`.
fn format_tool_use(name: &str, input: &Value) -> String {
    match name {
        "Write" => {
            let path = input_str(input, &["file_path", "path"]);
            let code = input_str(input, &["content"]);
            let lang = language_from_path(path);
            format!("`Write {path}`\n\n```{lang}\n{code}\n```")
        }
        "Edit" => {
            let path = input_str(input, &["file_path", "path"]);
            let new = input
                .get("new_string")
                .map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))
                .unwrap_or_default();
            match input.get("old_string").and_then(Value::as_str) {
                Some(old) => format!("`Edit {path}`\n\n```diff\n{}```", replacement_diff(old, &new)),
                None => {
                    let lang = language_from_path(path);
                    format!("`Edit {path}`\n\n```{lang}\n{new}\n```")
                }
            }
        }
        "MultiEdit" => {
            let path = input_str(input, &["file_path", "path"]);
            let mut diff = String::new();
            for e in input.get("edits").and_then(Value::as_array).into_iter().flatten() {
                if !diff.is_empty() {
                    diff.push_str("@@\n");
                }
                diff.push_str(&replacement_diff(
                    e.get("old_string").and_then(Value::as_str).unwrap_or(""),
                    e.get("new_string").and_then(Value::as_str).unwrap_or(""),
                ));
            }
            format!("`MultiEdit {path}`\n\n```diff\n{diff}```")
        }
        "Bash" => {
            let command = input_str(input, &["command", "cmd"]);
            format!("`Bash`\n\n```bash\n{command}\n```")
        }
        "Patch" => {
            let patch = input_str(input, &["patch"]);
            format!("`Patch`\n\n```diff\n{patch}\n```")
        }
        "exec" => {
            let code = input_str(input, &["code"]);
            format!("`exec`\n\n```javascript\n{code}\n```")
        }
        _ => {
            let detail = input_str(
                input,
                &["file_path", "path", "pattern", "url", "query", "command", "description", "prompt"],
            );
            let detail: String = detail.split_whitespace().collect::<Vec<_>>().join(" ");
            let detail: String = detail.chars().take(160).collect();
            if detail.is_empty() {
                format!("`{name}`")
            } else {
                format!("`{name} {detail}`")
            }
        }
    }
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

pub(crate) fn build_title(cwd: Option<&str>, first_user: Option<&str>) -> String {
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
pub(crate) fn is_synthetic_local_wrapper(text: &str) -> bool {
    let t = text.trim();
    t.starts_with('<') && t.contains("</") && !t.starts_with("<pasted_content")
}

pub(crate) fn into_message(id: String, sender: &str, block: Block, ts: &Option<String>, model: Option<String>) -> NormalizedMessage {
    NormalizedMessage {
        id,
        sender: sender.to_string(),
        text: block.text,
        created_at: ts.clone(),
        kind: block.kind.to_string(),
        model: if sender == "assistant" { model } else { None },
        meta: block.meta.map(|m| m.to_string()),
    }
}

/// Remove every `<tag>…</tag>` section. Claude Code appends system reminders
/// to real user turns; they are context for the model, not something typed.
pub(crate) fn strip_tag_sections(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        out.push_str(&rest[..start]);
        match rest[start..].find(&close) {
            Some(end) => rest = &rest[start + end + close.len()..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

fn tag_inner<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim())
}

/// `<command-name>/compact</command-name>…<command-args>keep it short</command-args>`
/// → `/compact keep it short`.
fn slash_command(text: &str) -> Option<String> {
    let name = tag_inner(text, "command-name")?;
    let name = if name.starts_with('/') { name.to_string() } else { format!("/{name}") };
    match tag_inner(text, "command-args").filter(|a| !a.is_empty()) {
        Some(args) => Some(format!("{name} {args}")),
        None => Some(name),
    }
}

pub(crate) const COMPACT_PREFIX: &str = "This session is being continued from a previous conversation";

// ─── Claude Code (~/.claude/projects/**/<session>.jsonl) ─────────────────────

/// Subagent transcripts (`<session>/subagents/agent-*.jsonl`) and the CLI's
/// own journal sit beside real sessions. A subagent's work already shows up in
/// its parent as the Task call and its result, so importing them would add a
/// second, context-free copy as a separate conversation.
pub(crate) fn is_claude_side_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.starts_with("agent-")
        || name == "journal.jsonl"
        || path.components().any(|c| c.as_os_str() == "subagents")
}

fn claude_usage(message: &Value) -> Option<TokenUsage> {
    let u = message.get("usage")?;
    let n = |k: &str| u.get(k).and_then(Value::as_i64).unwrap_or(0);
    Some(TokenUsage {
        input: n("input_tokens"),
        output: n("output_tokens"),
        cache_read: n("cache_read_input_tokens"),
        cache_write: n("cache_creation_input_tokens"),
    })
}

pub(crate) fn sum_usage<'a>(parts: impl Iterator<Item = &'a TokenUsage>) -> TokenUsage {
    let mut t = TokenUsage::default();
    for u in parts {
        t.input += u.input;
        t.output += u.output;
        t.cache_read += u.cache_read;
        t.cache_write += u.cache_write;
    }
    t
}

pub(crate) fn parse_claude_code_session(path: &Path) -> Option<NormalizedConversation> {
    if is_claude_side_file(path) {
        return None;
    }
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let session_id = path.file_stem()?.to_str()?.to_string();
    let mut cwd: Option<String> = None;
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut ai_title: Option<String> = None;
    let mut custom_title: Option<String> = None;
    // One API response is written as several lines (one per content block),
    // each repeating the same `usage`; keyed by message id so it counts once.
    let mut usage: HashMap<String, TokenUsage> = HashMap::new();

    for line in reader.lines().map_while(Result::ok) {
        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "ai-title" => {
                ai_title = value.get("aiTitle").and_then(Value::as_str).map(String::from);
                continue;
            }
            "custom-title" => {
                custom_title = value
                    .get("customTitle")
                    .or_else(|| value.get("title"))
                    .and_then(Value::as_str)
                    .map(String::from);
                continue;
            }
            "user" | "assistant" => {}
            _ => continue,
        }
        // Inline subagent turns (older CLIs wrote them into the parent file).
        if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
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
        if ty == "assistant" {
            if let (Some(mid), Some(u)) = (message.get("id").and_then(Value::as_str), claude_usage(message)) {
                usage.insert(mid.to_string(), u);
            }
        }
        let is_compact = value.get("isCompactSummary").and_then(Value::as_bool) == Some(true);
        let is_meta_flag = value.get("isMeta").and_then(Value::as_bool) == Some(true);

        // Split the turn's content into per-block messages so tool calls,
        // results, and thinking are preserved (tagged by `kind`) and filterable.
        let blocks = message.get("content").map(extract_blocks).unwrap_or_default();
        if blocks.is_empty() {
            continue;
        }
        let mut pushed = false;
        for (i, mut block) in blocks.into_iter().enumerate() {
            // "meta" = CLI-injected local content riding on a user-role turn —
            // shown in the transcript but kept out of the human-input count/nav
            // and search role scoping. Tool output (tool_use/tool_result/thinking)
            // is agent-side work, so it's tagged "assistant", never "human".
            let sender = if block.kind != "text" || ty != "user" {
                "assistant"
            } else if is_compact || block.text.trim_start().starts_with(COMPACT_PREFIX) {
                block.meta = Some(serde_json::json!({ "event": "compact" }));
                "meta"
            } else {
                let cleaned = strip_tag_sections(&block.text, "system-reminder");
                let cleaned = cleaned.trim();
                if cleaned.is_empty() {
                    continue;
                }
                if let Some(cmd) = slash_command(cleaned) {
                    block = Block::event(cmd, "command");
                    "meta"
                } else if cleaned.starts_with("[Request interrupted by user") {
                    block = Block::event(cleaned, "interrupted");
                    "meta"
                } else {
                    block.text = cleaned.to_string();
                    if is_meta_flag || is_synthetic_local_wrapper(cleaned) {
                        "meta"
                    } else {
                        "human"
                    }
                }
            };
            let msg_id = turn_uuid
                .clone()
                .map(|u| format!("{u}_{i}"))
                .unwrap_or_else(|| format!("{session_id}_{}", messages.len()));
            messages.push(into_message(msg_id, sender, block, &ts, turn_model.clone()));
            pushed = true;
        }
        if pushed {
            if created_at.is_none() {
                created_at = ts.clone();
            }
            if ts.is_some() {
                updated_at = ts.clone();
            }
        }
    }

    if messages.is_empty() {
        return None;
    }

    let first_user = messages
        .iter()
        .find(|m| m.sender == "human")
        .map(|m| m.text.as_str());
    let named = custom_title.as_deref().or(ai_title.as_deref()).filter(|t| !t.trim().is_empty());
    let title = build_title(cwd.as_deref(), named.or(first_user));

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
        usage: sum_usage(usage.values()),
    })
}

// ─── Codex CLI (~/.codex/sessions/**/rollout-*.jsonl) ────────────────────────

/// Archived rollouts live beside the live ones, under `archived_sessions`.
fn codex_extra_dirs(sessions: &Path) -> Vec<PathBuf> {
    sessions
        .parent()
        .map(|p| vec![p.join("archived_sessions")])
        .unwrap_or_default()
}

type TitleIndex = std::sync::Arc<HashMap<String, String>>;

/// Thread names from `~/.codex/session_index.jsonl` (later lines win). Cached
/// per file + mtime: every rollout in a scan looks its title up here.
fn codex_thread_names(rollout: &Path) -> Option<TitleIndex> {
    use std::sync::Mutex;
    static CACHE: Mutex<Option<(PathBuf, std::time::SystemTime, TitleIndex)>> = Mutex::new(None);

    let index = rollout.ancestors().skip(1).take(6).map(|d| d.join("session_index.jsonl")).find(|p| p.is_file())?;
    let mtime = std::fs::metadata(&index).and_then(|m| m.modified()).ok()?;
    let mut guard = CACHE.lock().ok()?;
    if let Some((p, t, names)) = guard.as_ref() {
        if *p == index && *t == mtime {
            return Some(names.clone());
        }
    }
    let mut names = HashMap::new();
    for line in BufReader::new(File::open(&index).ok()?).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if let (Some(id), Some(name)) = (
            v.get("id").and_then(Value::as_str),
            v.get("thread_name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()),
        ) {
            names.insert(id.to_string(), name.to_string());
        }
    }
    let names = std::sync::Arc::new(names);
    *guard = Some((index, mtime, names.clone()));
    Some(names)
}

/// What the human actually asked, out of a Codex user turn. Codex injects
/// AGENTS.md and environment context as user messages, and the VS Code
/// extension wraps the prompt in its own context preamble.
fn clean_codex_user_text(text: &str) -> Option<String> {
    let t = text.trim();
    if t.starts_with("# AGENTS.md instructions") || is_synthetic_local_wrapper(t) {
        return None;
    }
    const VSCODE: &str = "## My request for Codex:";
    if let Some(i) = t.find(VSCODE) {
        let req = t[i + VSCODE.len()..].trim();
        return (!req.is_empty()).then(|| req.to_string());
    }
    Some(t.to_string())
}

/// Codex's shell tools under the names the reader knows.
fn codex_tool(name: &str, args: Value) -> (String, Value) {
    match name {
        "exec_command" => {
            let mut input = serde_json::json!({ "command": args.get("cmd").cloned().unwrap_or(Value::Null) });
            if let Some(w) = args.get("workdir") {
                input["workdir"] = w.clone();
            }
            ("Bash".into(), input)
        }
        "shell" | "container.exec" | "local_shell" => {
            let cmd = match args.get("command") {
                Some(Value::Array(parts)) => {
                    let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
                    // `["bash", "-lc", "<script>"]` → the script itself.
                    if parts.len() == 3 && parts[1] == "-lc" {
                        parts[2].to_string()
                    } else {
                        parts.join(" ")
                    }
                }
                Some(Value::String(s)) => s.clone(),
                _ => String::new(),
            };
            ("Bash".into(), serde_json::json!({ "command": cmd }))
        }
        "apply_patch" => {
            let patch = args.get("input").cloned().unwrap_or(args);
            ("Patch".into(), serde_json::json!({ "patch": patch }))
        }
        _ => (name.to_string(), args),
    }
}

/// Text of a Codex tool output plus whether it reports a failure. Outputs are
/// a string (sometimes JSON `{output, metadata: {exit_code}}`) or an array of
/// `input_text` parts.
fn codex_output(output: Option<&Value>) -> (String, bool) {
    let text = match output {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(_)) => output.map(|v| v.to_string()).unwrap_or_default(),
        _ => String::new(),
    };
    if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&text) {
        if let Some(out) = m.get("output").and_then(Value::as_str) {
            let code = m.get("metadata").and_then(|x| x.get("exit_code")).and_then(Value::as_i64).unwrap_or(0);
            return (out.to_string(), code != 0);
        }
    }
    let failed = ["Process exited with code ", "Exit code: "].iter().any(|marker| {
        text.find(marker).is_some_and(|i| {
            let digits: String = text[i + marker.len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<i64>().is_ok_and(|c| c != 0)
        })
    });
    (text, failed)
}

fn parse_codex_session(path: &Path) -> Option<NormalizedConversation> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut messages: Vec<NormalizedMessage> = Vec::new();
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut usage = TokenUsage::default();
    // Codex records the model on the session/turn envelope rather than on the
    // message itself; `turn_context` is re-emitted whenever it changes, so we
    // carry the latest one forward onto the assistant turns that follow.
    let mut current_model: Option<String> = None;
    let mut seen_meta = false;

    for line in reader.lines().map_while(Result::ok) {
        let value: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = value.get("timestamp").and_then(Value::as_str).map(String::from);
        let payload = value.get("payload");

        let mut out: Vec<(&str, Block)> = Vec::new();
        match ty {
            "turn_context" => {
                if let Some(m) = payload.and_then(|p| p.get("model")).and_then(Value::as_str) {
                    current_model = Some(m.to_string());
                }
                continue;
            }
            "session_meta" => {
                // Keep the FIRST session_meta, not the last. A resumed session
                // writes a second one describing the session it forked from, and
                // that parent id is shared by every file resumed off it — taking
                // the last one collapsed 74 Codex sessions into 31 ids, so 43 were
                // lost and the survivors swapped content on every rescan. The first
                // entry is the file's own identity and matches its filename uuid.
                if !seen_meta {
                    seen_meta = true;
                    // A spawned subagent writes its own rollout; the parent's
                    // spawn/wait calls already carry what it reported back.
                    if payload.and_then(|p| p.get("source")).and_then(|s| s.get("subagent")).is_some() {
                        return None;
                    }
                }
                if session_id.is_none() {
                    session_id = payload.and_then(|p| p.get("id")).and_then(Value::as_str).map(String::from);
                }
                if cwd.is_none() {
                    cwd = payload.and_then(|p| p.get("cwd")).and_then(Value::as_str).map(String::from);
                }
                if current_model.is_none() {
                    current_model = payload
                        .and_then(|p| p.get("model").or_else(|| p.get("collaboration_mode").and_then(|c| c.get("model"))))
                        .and_then(Value::as_str)
                        .map(String::from);
                }
                if created_at.is_none() {
                    created_at = ts;
                }
                continue;
            }
            "compacted" => {
                let text = payload.and_then(|p| p.get("message")).and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    let mut b = Block::text("text", text);
                    b.meta = Some(serde_json::json!({ "event": "compact" }));
                    out.push(("meta", b));
                }
            }
            "event_msg" => match payload.and_then(|p| p.get("type")).and_then(Value::as_str) {
                Some("token_count") => {
                    if let Some(t) = payload.and_then(|p| p.pointer("/info/total_token_usage")) {
                        let n = |k: &str| t.get(k).and_then(Value::as_i64).unwrap_or(0);
                        let cached = n("cached_input_tokens");
                        usage = TokenUsage {
                            input: (n("input_tokens") - cached).max(0),
                            output: n("output_tokens"),
                            cache_read: cached,
                            cache_write: n("cache_write_input_tokens"),
                        };
                    }
                    continue;
                }
                Some("turn_aborted") => out.push(("meta", Block::event("[Request interrupted by user]", "interrupted"))),
                _ => continue,
            },
            "response_item" => {
                let Some(p) = payload else { continue };
                let call_id = p.get("call_id").and_then(Value::as_str);
                match p.get("type").and_then(Value::as_str).unwrap_or("") {
                    "message" => {
                        let role = p.get("role").and_then(Value::as_str).unwrap_or("");
                        // Only real conversation turns — skip developer/system/instruction roles.
                        if role != "user" && role != "assistant" {
                            continue;
                        }
                        for mut b in p.get("content").map(extract_blocks).unwrap_or_default() {
                            if role == "user" && b.kind == "text" {
                                match clean_codex_user_text(&b.text) {
                                    Some(t) => b.text = t,
                                    None => continue,
                                }
                                out.push(("human", b));
                            } else {
                                out.push(("assistant", b));
                            }
                        }
                    }
                    "reasoning" => {
                        let summary: Vec<&str> = p
                            .get("summary")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(|s| s.get("text").and_then(Value::as_str))
                            .collect();
                        let text = summary.join("\n\n");
                        if !text.trim().is_empty() {
                            out.push(("assistant", Block::text("thinking", text)));
                        }
                    }
                    "function_call" => {
                        let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let args = match p.get("arguments") {
                            Some(Value::String(s)) => serde_json::from_str(s).unwrap_or(Value::String(s.clone())),
                            Some(v) => v.clone(),
                            None => Value::Null,
                        };
                        let (tool, input) = codex_tool(name, args);
                        out.push(("assistant", tool_use_block(&tool, &input, call_id)));
                    }
                    "custom_tool_call" => {
                        let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let raw = p.get("input").and_then(Value::as_str).unwrap_or("").to_string();
                        let (tool, input) = match name {
                            "apply_patch" => ("Patch".to_string(), serde_json::json!({ "patch": raw })),
                            "exec" => ("exec".to_string(), serde_json::json!({ "code": raw })),
                            other => (other.to_string(), serde_json::json!({ "input": raw })),
                        };
                        out.push(("assistant", tool_use_block(&tool, &input, call_id)));
                    }
                    "local_shell_call" => {
                        let args = p.get("action").cloned().unwrap_or(Value::Null);
                        let (tool, input) = codex_tool("local_shell", args);
                        out.push(("assistant", tool_use_block(&tool, &input, call_id)));
                    }
                    "web_search_call" => {
                        let query = p.pointer("/action/query").and_then(Value::as_str).unwrap_or("");
                        out.push((
                            "assistant",
                            tool_use_block("WebSearch", &serde_json::json!({ "query": query }), p.get("id").and_then(Value::as_str)),
                        ));
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let (text, failed) = codex_output(p.get("output"));
                        out.push(("assistant", tool_result_block(&text, call_id, failed, Vec::new())));
                    }
                    _ => continue,
                }
            }
            _ => continue,
        }
        if out.is_empty() {
            continue;
        }
        if created_at.is_none() {
            created_at = ts.clone();
        }
        if ts.is_some() {
            updated_at = ts.clone();
        }
        let sid = session_id.clone().unwrap_or_else(|| {
            path.file_stem().and_then(|s| s.to_str()).unwrap_or("codex").to_string()
        });
        for (sender, block) in out {
            let sender = if block.kind != "text" { "assistant" } else { sender };
            let id = format!("{sid}_{}", messages.len());
            messages.push(into_message(id, sender, block, &ts, current_model.clone()));
        }
    }

    if messages.is_empty() {
        return None;
    }

    let session_id = session_id.or_else(|| path.file_stem().and_then(|s| s.to_str()).map(String::from))?;

    let first_user = messages
        .iter()
        .find(|m| m.sender == "human")
        .map(|m| m.text.as_str());
    let named = codex_thread_names(path).and_then(|n| n.get(&session_id).cloned());
    let title = build_title(cwd.as_deref(), named.as_deref().or(first_user));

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
        usage,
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

        let mut blocks: Vec<Block> = Vec::new();
        for block in value.get("blocks").and_then(Value::as_array).into_iter().flatten() {
            let bty = block.get("type").and_then(Value::as_str).unwrap_or("");
            let text = block.get("text").and_then(Value::as_str).unwrap_or("");
            match bty {
                "text" if !text.trim().is_empty() => blocks.push(Block::text("text", text)),
                "thinking" if !text.trim().is_empty() => blocks.push(Block::text("thinking", text)),
                "tool_call" => {
                    let call = pi_tool_as_tool_use(block);
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let call_id = block.get("id").or_else(|| block.get("toolCallId")).and_then(Value::as_str);
                    blocks.push(tool_use_block(name, &call["input"], call_id));
                    let result = pi_tool_result_text(block);
                    if !result.trim().is_empty() {
                        let failed = block.pointer("/result/isError").and_then(Value::as_bool).unwrap_or(false);
                        blocks.push(tool_result_block(&result, call_id, failed, Vec::new()));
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
        for (i, block) in blocks.into_iter().enumerate() {
            let sender = if block.kind == "text" && role == "user" { "human" } else { "assistant" };
            let msg_id = turn_id
                .clone()
                .map(|u| format!("{u}_{i}"))
                .unwrap_or_else(|| format!("{session_id}_{}", messages.len()));
            messages.push(into_message(msg_id, sender, block, &ts, turn_model.clone()));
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
        usage: TokenUsage::default(),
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
        let mut blocks: Vec<Block> = Vec::new();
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
                    blocks.push(Block::text("text", text));
                }
                sender = "human";
            }
            "assistant/message" => {
                let parts = data.and_then(|d| d.pointer("/message/content")).and_then(Value::as_array);
                for part in parts.into_iter().flatten() {
                    let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                    match part.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" if !text.trim().is_empty() => blocks.push(Block::text("text", text)),
                        "reasoning" if !text.trim().is_empty() => blocks.push(Block::text("thinking", text)),
                        "tool-call" => {
                            let call = dsh_tool_as_tool_use(part);
                            let name = call.get("name").and_then(Value::as_str).unwrap_or("tool");
                            blocks.push(tool_use_block(name, &call["input"], part.get("id").and_then(Value::as_str)));
                        }
                        _ => {}
                    }
                }
                sender = "assistant";
            }
            "tool/result" => {
                let text = dsh_text_parts(data.and_then(|d| d.pointer("/message/content")));
                if !text.trim().is_empty() {
                    let call_id = data.and_then(|d| d.pointer("/message/toolCallId")).and_then(Value::as_str);
                    let failed = data.and_then(|d| d.pointer("/message/isError")).and_then(Value::as_bool).unwrap_or(false);
                    blocks.push(tool_result_block(&text, call_id, failed, Vec::new()));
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
        for (i, block) in blocks.into_iter().enumerate() {
            messages.push(into_message(format!("{sid}_{seq}_{i}"), sender, block, &ts, model.clone()));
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
        usage: TokenUsage::default(),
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

#[cfg(test)]
mod structured_parse_tests {
    use super::*;
    use std::io::Write;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cf_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn meta(m: &NormalizedMessage) -> Value {
        serde_json::from_str(m.meta.as_deref().unwrap_or("null")).unwrap()
    }

    #[test]
    fn claude_subagent_and_journal_files_are_not_sessions() {
        let dir = tmp("cc_side");
        let sub = dir.join("sess").join("subagents");
        std::fs::create_dir_all(&sub).unwrap();
        let line = r##"{"type":"user","uuid":"u","message":{"content":"hi"}}"##;
        for p in [sub.join("agent-abc.jsonl"), dir.join("journal.jsonl"), sub.join("x.jsonl")] {
            std::fs::write(&p, line).unwrap();
            assert!(parse_claude_code_session(&p).is_none(), "{p:?} must be skipped");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_tool_calls_results_and_cli_events_keep_structure() {
        let dir = tmp("cc_struct");
        let path = dir.join("s1.jsonl");
        let mut f = File::create(&path).unwrap();
        let lines = [
            r##"{"type":"user","cwd":"/tmp/proj","timestamp":"2026-01-01T00:00:00Z","uuid":"u1","message":{"content":"fix it<system-reminder>be careful</system-reminder>"}}"##,
            r##"{"type":"assistant","timestamp":"2026-01-01T00:00:01Z","uuid":"a1","message":{"id":"m1","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":7},"content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/tmp/proj/a.rs","old_string":"let a = 1;","new_string":"let a = 2;"}}]}}"##,
            r##"{"type":"assistant","timestamp":"2026-01-01T00:00:01Z","uuid":"a1b","message":{"id":"m1","model":"claude-opus-5","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":7},"content":[{"type":"text","text":"done"}]}}"##,
            r##"{"type":"user","timestamp":"2026-01-01T00:00:02Z","uuid":"u2","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":[{"type":"text","text":"denied"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}]}]}}"##,
            r##"{"type":"user","timestamp":"2026-01-01T00:00:03Z","uuid":"u3","isSidechain":true,"message":{"content":"subagent prompt"}}"##,
            r##"{"type":"user","timestamp":"2026-01-01T00:00:04Z","uuid":"u4","isCompactSummary":true,"message":{"content":"This session is being continued from a previous conversation. Summary: …"}}"##,
            r##"{"type":"user","timestamp":"2026-01-01T00:00:05Z","uuid":"u5","message":{"content":"<command-name>/compact</command-name><command-message>compact</command-message><command-args>keep tests</command-args>"}}"##,
            r##"{"type":"user","timestamp":"2026-01-01T00:00:06Z","uuid":"u6","message":{"content":[{"type":"text","text":"[Request interrupted by user]"}]}}"##,
            r##"{"type":"ai-title","aiTitle":"Fix the counter"}"##,
        ];
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        drop(f);

        let conv = parse_claude_code_session(&path).unwrap();
        let m = &conv.messages;
        assert_eq!(m.len(), 7, "sidechain line dropped: {:?}", m.iter().map(|x| &x.text).collect::<Vec<_>>());
        assert_eq!((m[0].sender.as_str(), m[0].text.as_str()), ("human", "fix it"));

        assert_eq!(m[1].kind, "tool_use");
        assert!(m[1].text.contains("-let a = 1;") && m[1].text.contains("+let a = 2;"), "{}", m[1].text);
        let call = meta(&m[1]);
        assert_eq!(call["tool"], "Edit");
        assert_eq!(call["callId"], "t1");
        assert_eq!(call["input"]["old_string"], "let a = 1;");

        assert_eq!(m[3].kind, "tool_result");
        assert!(m[3].text.contains("denied") && m[3].text.contains("data:image/png;base64,AAAA"));
        assert_eq!(meta(&m[3]), serde_json::json!({"callId": "t1", "isError": true}));

        assert_eq!(m[2].text, "done");
        assert_eq!((m[4].sender.as_str(), meta(&m[4])["event"].as_str()), ("meta", Some("compact")));
        assert_eq!((m[5].sender.as_str(), m[5].text.as_str()), ("meta", "/compact keep tests"));
        assert_eq!(meta(&m[5])["event"], "command");
        assert_eq!((m[6].sender.as_str(), meta(&m[6])["event"].as_str()), ("meta", Some("interrupted")));

        assert_eq!(conv.title, "proj · Fix the counter");
        assert_eq!(
            conv.usage,
            TokenUsage { input: 10, output: 5, cache_read: 100, cache_write: 7 },
            "usage repeated across lines of one response counts once"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_slash_command_is_rendered_readably() {
        assert_eq!(
            slash_command("<command-name>/compact</command-name><command-message>compact</command-message><command-args>keep tests</command-args>").as_deref(),
            Some("/compact keep tests")
        );
        assert_eq!(strip_tag_sections("a<system-reminder>x</system-reminder>b", "system-reminder"), "ab");
    }

    #[test]
    fn codex_keeps_tool_calls_reasoning_and_usage_and_skips_injected_context() {
        let dir = tmp("codex_struct");
        let sessions = dir.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(dir.join("session_index.jsonl"), r##"{"id":"s1","thread_name":"Build the thing"}"##).unwrap();
        let path = sessions.join("rollout-s1.jsonl");
        let mut f = File::create(&path).unwrap();
        let lines = [
            r##"{"type":"session_meta","timestamp":"2026-01-01T00:00:00Z","payload":{"id":"s1","cwd":"/tmp/proj","source":"cli"}}"##,
            r##"{"type":"response_item","timestamp":"2026-01-01T00:00:01Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for /tmp/proj\n..."}]}}"##,
            r##"{"type":"response_item","timestamp":"2026-01-01T00:00:01Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# Context from my IDE\n## My request for Codex:\nrun the build"}]}}"##,
            r##"{"type":"response_item","timestamp":"2026-01-01T00:00:02Z","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"**Planning**"}]}}"##,
            r##"{"type":"response_item","timestamp":"2026-01-01T00:00:03Z","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cargo build\"}","call_id":"c1"}}"##,
            r##"{"type":"response_item","timestamp":"2026-01-01T00:00:04Z","payload":{"type":"function_call_output","call_id":"c1","output":"Process exited with code 101\nOutput:\nerror"}}"##,
            r##"{"type":"response_item","timestamp":"2026-01-01T00:00:05Z","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"c2","input":"*** Begin Patch\n*** Update File: a.rs\n-x\n+y\n*** End Patch"}}"##,
            r##"{"type":"event_msg","timestamp":"2026-01-01T00:00:06Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":800,"output_tokens":50}}}}"##,
            r##"{"type":"event_msg","timestamp":"2026-01-01T00:00:07Z","payload":{"type":"turn_aborted","reason":"interrupted"}}"##,
        ];
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
        drop(f);

        let conv = parse_codex_session(&path).unwrap();
        let kinds: Vec<(&str, &str)> = conv.messages.iter().map(|m| (m.sender.as_str(), m.kind.as_str())).collect();
        assert_eq!(
            kinds,
            vec![
                ("human", "text"),
                ("assistant", "thinking"),
                ("assistant", "tool_use"),
                ("assistant", "tool_result"),
                ("assistant", "tool_use"),
                ("meta", "text"),
            ]
        );
        assert_eq!(conv.messages[0].text, "run the build");
        assert_eq!(meta(&conv.messages[2])["tool"], "Bash");
        assert_eq!(meta(&conv.messages[2])["input"]["command"], "cargo build");
        assert_eq!(meta(&conv.messages[3]), serde_json::json!({"callId": "c1", "isError": true}));
        assert_eq!(meta(&conv.messages[4])["tool"], "Patch");
        assert_eq!(conv.usage, TokenUsage { input: 200, output: 50, cache_read: 800, cache_write: 0 });
        assert_eq!(conv.title, "proj · Build the thing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_subagent_rollouts_are_not_sessions() {
        let dir = tmp("codex_sub");
        let path = dir.join("rollout-sub.jsonl");
        std::fs::write(
            &path,
            concat!(
                r##"{"type":"session_meta","payload":{"id":"k","source":{"subagent":{"thread_spawn":{"parent_thread_id":"p"}}}}}"##,
                "\n",
                r##"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"task"}]}}"##
            ),
        )
        .unwrap();
        assert!(parse_codex_session(&path).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Smoke test against the transcripts on this machine:
    /// `cargo test real_data -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_data_smoke() {
        for def in tool_defs() {
            let Some(dir) = (def.dir)() else { continue };
            let files = if def.multi.is_some() { Vec::new() } else { tool_files(&def, &dir) };
            let (mut sessions, mut msgs, mut tools, mut results, mut errors, mut events) = (0, 0, 0, 0, 0, 0);
            let mut tokens = 0i64;
            let t = std::time::Instant::now();
            let store: Vec<NormalizedConversation> = def.multi.map(|m| m(&dir)).unwrap_or_default();
            let parsed = files.iter().filter_map(|f| (def.parse)(f));
            for c in store.into_iter().chain(parsed) {
                sessions += 1;
                msgs += c.messages.len();
                tokens += c.usage.input + c.usage.output + c.usage.cache_read;
                for m in &c.messages {
                    match m.kind.as_str() {
                        "tool_use" => tools += 1,
                        "tool_result" => results += 1,
                        _ => {}
                    }
                    if m.meta.as_deref().is_some_and(|x| x.contains("\"isError\"")) {
                        errors += 1;
                    }
                    if m.meta.as_deref().is_some_and(|x| x.contains("\"event\"")) {
                        events += 1;
                    }
                }
            }
            println!(
                "{}: files={} sessions={} msgs={} tool_use={} tool_result={} errors={} events={} tokens={} in {:?}",
                def.tool, files.len(), sessions, msgs, tools, results, errors, events, tokens, t.elapsed()
            );
        }
    }
}

#[cfg(test)]
mod incremental_tests {
    use super::*;
    use std::sync::Mutex;

    fn line(uuid: &str, text: &str) -> String {
        format!(r#"{{"type":"user","cwd":"/tmp/p","timestamp":"2026-01-01T00:00:00Z","uuid":"{uuid}","message":{{"content":"{text}"}}}}"#)
    }

    #[test]
    fn unchanged_files_are_skipped_subagents_pruned_and_deletions_remembered() {
        let root = std::env::temp_dir().join(format!("cf_incr_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj = root.join("proj");
        std::fs::create_dir_all(proj.join("s1").join("subagents")).unwrap();
        let session = proj.join("s1.jsonl");
        let sub = proj.join("s1").join("subagents").join("agent-x.jsonl");
        std::fs::write(&session, line("u1", "hello there")).unwrap();
        std::fs::write(&sub, line("u2", "subagent task")).unwrap();

        let db_path = root.join("t.db");
        let db = Mutex::new(crate::db::open(&db_path).unwrap());
        // What an older version left behind: the subagent as its own session.
        db.lock().unwrap().execute(
            "INSERT INTO conversations (id, platform, title, imported_at, source_path) VALUES ('cc:agent-x', 'claude-code', 'sub', 'x', ?1)",
            [sub.to_string_lossy()],
        ).unwrap();

        let tools = vec!["claude-code".to_string()];
        let overrides: HashMap<String, String> =
            [("claude-code".to_string(), root.to_string_lossy().into_owned())].into();
        let run = |manual: bool| import_agent_sessions(&db, &tools, &overrides, &uuid::Uuid::new_v4().to_string(), None, manual).unwrap();
        let ids = || -> Vec<String> {
            let c = db.lock().unwrap();
            let mut st = c.prepare("SELECT id FROM conversations ORDER BY id").unwrap();
            st.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        };

        let first = run(false);
        assert_eq!((first.added, first.updated), (1, 0));
        assert_eq!(ids(), vec!["cc:s1"], "subagent conversation pruned");

        let second = run(false);
        assert_eq!((second.added, second.updated, second.skipped), (0, 0, 2), "unchanged files (session + subagent) not re-read");

        std::fs::write(&session, format!("{}\n{}", line("u1", "hello there"), line("u3", "more"))).unwrap();
        let third = run(false);
        assert_eq!(third.updated, 1, "a changed file is re-read");

        {
            let mut c = db.lock().unwrap();
            let tx = c.transaction().unwrap();
            tx.execute(
                "INSERT INTO excluded_conversations (id, excluded_at) VALUES ('cc:s1', 'now')",
                [],
            ).unwrap();
            crate::commands::delete_conversation_rows(&tx, "cc:s1").unwrap();
            tx.commit().unwrap();
        }
        run(false);
        assert!(ids().is_empty(), "a deleted session stays deleted on sync");
        let manual = run(true);
        assert_eq!(manual.added, 1, "manual import brings it back");
        assert_eq!(ids(), vec!["cc:s1"]);

        let _ = std::fs::remove_dir_all(&root);
    }
}

