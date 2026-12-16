use crate::agent_scan::{self, AgentSource};
use crate::db::DbState;
use crate::embed;
use crate::import;
use crate::keywords;
use crate::models::{
    ConversationSummary, EmbeddingStats, FavoriteRow, ImportBatchRow, ImportSummary, MessageRow,
    ModelRow, SearchHit, TagRow,
};
use rusqlite::params;
use serde::Serialize;
use tauri::ipc::Channel;
use tauri::{Emitter, Manager, State};
use uuid::Uuid;

#[derive(Serialize, Clone)]
pub struct ImportProgress {
    current: usize,
    total: usize,
    phase: String, // "parse" | "db"
}

// Progress is sent over a dedicated per-invocation Channel rather than a
// broadcast app.emit(): app-wide events go through a shared listeners mutex
// that, under contention from a concurrent background thread, can queue an
// event as "pending" and flush it only after a *later* event already got
// delivered — visibly reordering the stream (progress jumps to ~100% then
// drops back down). Channel::send() writes straight to the webview with no
// shared lock, so ordering is guaranteed.
#[tauri::command]
pub async fn import_zip_file(
    app: tauri::AppHandle,
    zip_path: String,
    on_progress: Channel<ImportProgress>,
) -> Result<ImportSummary, String> {
    let batch_id = Uuid::new_v4().to_string();
    // Signal that parsing has begun (total unknown yet)
    on_progress.send(ImportProgress { current: 0, total: 0, phase: "parse".to_string() }).ok();

    // ZIP parsing + DB writes are CPU/IO heavy; a plain sync command runs on
    // Tauri's main thread and would freeze the window (OS shows a spinning
    // wait cursor) for the whole import. Run it on a blocking thread instead.
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DbState>();
        let mut conn = state.0.lock().map_err(|e| e.to_string())?;
        import::import_zip(&mut conn, &zip_path, &batch_id, Some(&move |phase: &str, current, total| {
            on_progress.send(ImportProgress { current, total, phase: phase.to_string() }).ok();
        }))
    })
    .await
    .map_err(|e| e.to_string())?
}

fn sort_clause(sort: &str) -> &'static str {
    match sort {
        "oldest"          => "COALESCE(updated_at, created_at, imported_at) ASC",
        "most_messages"   => "message_count DESC",
        "fewest_messages" => "message_count ASC",
        _                 => "COALESCE(updated_at, created_at, imported_at) DESC",
    }
}

/// `conversations.models` holds the distinct models of a conversation joined
/// with commas (see import::distinct_models). Model ids never contain a comma.
fn split_models(raw: &str) -> Vec<String> {
    raw.split(',').filter(|s| !s.is_empty()).map(String::from).collect()
}

/// SQL predicate matching one model inside that comma-joined column. Wrapping
/// both sides in commas keeps it an exact element match, so "gpt-5" doesn't
/// match "gpt-5-codex".
const MODEL_MATCH: &str = "(?{n} = '' OR INSTR(',' || {col} || ',', ',' || ?{n} || ',') > 0)";

fn model_clause(col: &str, n: usize) -> String {
    MODEL_MATCH.replace("{col}", col).replace("{n}", &n.to_string())
}

#[tauri::command]
pub fn list_conversations(
    state: State<DbState>,
    query: Option<String>,
    platform: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    min_messages: Option<i64>,
    max_messages: Option<i64>,
    model_filter: Option<String>,
    sort: Option<String>,
    limit: i64,
    offset: i64,
) -> Result<Vec<ConversationSummary>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;

    let plat_filter = platform.unwrap_or_default();
    let trimmed_query = query.unwrap_or_default().trim().to_string();
    let df = date_from.unwrap_or_default();
    let dt = date_to.unwrap_or_default();
    let min_msg = min_messages.unwrap_or(0);
    let max_msg = max_messages.unwrap_or(0); // 0 = no upper limit
    let model = model_filter.unwrap_or_default();
    let sort_str = sort.as_deref().unwrap_or("newest");
    let order = sort_clause(sort_str);

    let mut rows_out = Vec::new();

    if trimmed_query.is_empty() {
        let model_sql = model_clause("models", 6);
        let sql = format!(
            "SELECT id, platform, title, summary, url, created_at, updated_at, message_count, models, cwd, source_path, tokens_in, tokens_out, tokens_cache_read, tokens_cache_write
             FROM conversations
             WHERE (?1 = '' OR platform = ?1)
               AND (?2 = '' OR DATE(COALESCE(updated_at, created_at, imported_at)) >= ?2)
               AND (?3 = '' OR DATE(COALESCE(updated_at, created_at, imported_at)) <= ?3)
               AND (?4 = 0 OR message_count >= ?4)
               AND (?5 = 0 OR message_count <= ?5)
               AND {model_sql}
             ORDER BY {order}
             LIMIT ?7 OFFSET ?8"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(params![plat_filter, df, dt, min_msg, max_msg, model, limit, offset])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            rows_out.push(ConversationSummary {
                id: row.get(0).map_err(|e| e.to_string())?,
                platform: row.get(1).map_err(|e| e.to_string())?,
                title: row.get(2).map_err(|e| e.to_string())?,
                summary: row.get(3).map_err(|e| e.to_string())?,
                url: row.get(4).map_err(|e| e.to_string())?,
                created_at: row.get(5).map_err(|e| e.to_string())?,
                updated_at: row.get(6).map_err(|e| e.to_string())?,
                message_count: row.get(7).map_err(|e| e.to_string())?,
                models: split_models(&row.get::<_, String>(8).map_err(|e| e.to_string())?),
                cwd: row.get(9).map_err(|e| e.to_string())?,
                source_path: row.get(10).map_err(|e| e.to_string())?,
                tokens: [row.get(11).map_err(|e| e.to_string())?, row.get(12).map_err(|e| e.to_string())?, row.get(13).map_err(|e| e.to_string())?, row.get(14).map_err(|e| e.to_string())?],
            });
        }
    } else {
        let Some(tq) = crate::search::TextQuery::parse(&trimmed_query) else { return Ok(vec![]) };
        let fts_query = tq.param();
        let where_text = tq.where_sql(1);
        let order_text = tq.order_sql();
        let table = tq.table();
        let model_sql = model_clause("c.models", 7);
        let sql = format!(
            "SELECT c.id, c.platform, c.title, c.summary, c.url, c.created_at, c.updated_at, c.message_count, c.models, c.cwd, c.source_path, c.tokens_in, c.tokens_out, c.tokens_cache_read, c.tokens_cache_write
             FROM {table} si
             JOIN conversations c ON c.id = si.conversation_id
             WHERE {where_text}
               AND (?2 = '' OR c.platform = ?2)
               AND (?3 = '' OR DATE(COALESCE(c.updated_at, c.created_at)) >= ?3)
               AND (?4 = '' OR DATE(COALESCE(c.updated_at, c.created_at)) <= ?4)
               AND (?5 = 0 OR c.message_count >= ?5)
               AND (?6 = 0 OR c.message_count <= ?6)
               AND {model_sql}
             ORDER BY {order_text}
             LIMIT 500"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(params![fts_query, plat_filter, df, dt, min_msg, max_msg, model])
            .map_err(|e| e.to_string())?;
        let mut seen = std::collections::HashSet::new();
        let mut ranked = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let id: String = row.get(0).map_err(|e| e.to_string())?;
            if !seen.insert(id.clone()) { continue; }
            ranked.push(ConversationSummary {
                id,
                platform: row.get(1).map_err(|e| e.to_string())?,
                title: row.get(2).map_err(|e| e.to_string())?,
                summary: row.get(3).map_err(|e| e.to_string())?,
                url: row.get(4).map_err(|e| e.to_string())?,
                created_at: row.get(5).map_err(|e| e.to_string())?,
                updated_at: row.get(6).map_err(|e| e.to_string())?,
                message_count: row.get(7).map_err(|e| e.to_string())?,
                models: split_models(&row.get::<_, String>(8).map_err(|e| e.to_string())?),
                cwd: row.get(9).map_err(|e| e.to_string())?,
                source_path: row.get(10).map_err(|e| e.to_string())?,
                tokens: [row.get(11).map_err(|e| e.to_string())?, row.get(12).map_err(|e| e.to_string())?, row.get(13).map_err(|e| e.to_string())?, row.get(14).map_err(|e| e.to_string())?],
            });
        }
        let start = offset.max(0) as usize;
        let end = (start + limit.max(0) as usize).min(ranked.len());
        rows_out = if start < ranked.len() { ranked[start..end].to_vec() } else { vec![] };
    }

    Ok(rows_out)
}

/// How many conversations are still waiting to be (re)indexed after the
/// search index was upgraded. Search results are incomplete until it is 0.
#[tauri::command]
pub fn search_index_pending(state: State<DbState>) -> Result<i64, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    Ok(crate::search::pending(&conn))
}

#[tauri::command]
pub fn count_conversations(state: State<DbState>) -> Result<i64, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    conn.query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))
        .map_err(|e| e.to_string())
}

/// Every model seen across imported conversations, most used first — feeds
/// the model filter in the UI. Counted per conversation (not per message) so
/// a long session doesn't outweigh many short ones.
/// Platforms that actually have conversations, with how many — the platform
/// filter only offers these.
#[tauri::command]
pub fn list_platforms(state: State<DbState>) -> Result<Vec<(String, i64)>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT platform, COUNT(*) FROM conversations GROUP BY platform")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_models(state: State<DbState>) -> Result<Vec<ModelRow>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT models FROM conversations WHERE models != ''")
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut counts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let raw: String = row.get(0).map_err(|e| e.to_string())?;
        for m in split_models(&raw) {
            *counts.entry(m).or_insert(0) += 1;
        }
    }
    let mut out: Vec<ModelRow> = counts
        .into_iter()
        .map(|(model, conversation_count)| ModelRow { model, conversation_count })
        .collect();
    out.sort_by(|a, b| {
        b.conversation_count
            .cmp(&a.conversation_count)
            .then_with(|| a.model.cmp(&b.model))
    });
    Ok(out)
}

#[tauri::command]
pub fn get_conversation(
    state: State<DbState>,
    id: String,
) -> Result<(ConversationSummary, Vec<MessageRow>), String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let conv = conn
        .query_row(
            "SELECT id, platform, title, summary, url, created_at, updated_at, message_count, models, cwd, source_path, tokens_in, tokens_out, tokens_cache_read, tokens_cache_write FROM conversations WHERE id = ?1",
            params![id],
            |row| {
                Ok(ConversationSummary {
                    id: row.get(0)?,
                    platform: row.get(1)?,
                    title: row.get(2)?,
                    summary: row.get(3)?,
                    url: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    message_count: row.get(7)?,
                    models: split_models(&row.get::<_, String>(8)?),
                cwd: row.get(9)?,
                source_path: row.get(10)?,
                tokens: [row.get(11)?, row.get(12)?, row.get(13)?, row.get(14)?],
                })
            },
        )
        .map_err(|e| e.to_string())?;

    let mut stmt = conn
        .prepare("SELECT id, conversation_id, sender, text, created_at, seq, kind, model, meta FROM messages WHERE conversation_id = ?1 ORDER BY seq ASC")
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query(params![id]).map_err(|e| e.to_string())?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        messages.push(MessageRow {
            id: row.get(0).map_err(|e| e.to_string())?,
            conversation_id: row.get(1).map_err(|e| e.to_string())?,
            sender: row.get(2).map_err(|e| e.to_string())?,
            text: row.get(3).map_err(|e| e.to_string())?,
            created_at: row.get(4).map_err(|e| e.to_string())?,
            seq: row.get(5).map_err(|e| e.to_string())?,
            kind: row.get(6).map_err(|e| e.to_string())?,
            model: row.get(7).map_err(|e| e.to_string())?,
            meta: row.get(8).map_err(|e| e.to_string())?,
        });
    }

    Ok((conv, messages))
}

/// Claude Code and Codex sessions record their working directory in
/// `conversations.cwd` (see agent_scan.rs); ZIP-imported platforms leave it
/// empty. Used to group every session under a project directory regardless of
/// which tool produced it.
#[tauri::command]
pub fn list_conversations_by_path(state: State<DbState>, path: String) -> Result<Vec<ConversationSummary>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT id, platform, title, summary, url, created_at, updated_at, message_count, models, cwd, source_path, tokens_in, tokens_out, tokens_cache_read, tokens_cache_write
             FROM conversations
             WHERE cwd = ?1 AND cwd != ''
             ORDER BY COALESCE(updated_at, created_at) DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![path], |row| {
            Ok(ConversationSummary {
                id: row.get(0)?,
                platform: row.get(1)?,
                title: row.get(2)?,
                summary: row.get(3)?,
                url: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
                message_count: row.get(7)?,
                models: split_models(&row.get::<_, String>(8)?),
                cwd: row.get(9)?,
                source_path: row.get(10)?,
                tokens: [row.get(11)?, row.get(12)?, row.get(13)?, row.get(14)?],
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// Full-text search scoped to every conversation sharing a working directory
/// (`cwd`), across whichever tool produced them — mirrors search_all's
/// FTS query and one-hit-per-conversation dedup, just filtered by path
/// instead of platform/date/message-count.
#[tauri::command]
pub fn search_conversations_by_path(
    state: State<DbState>,
    path: String,
    query: String,
) -> Result<Vec<SearchHit>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    let Some(tq) = crate::search::TextQuery::parse(trimmed) else { return Ok(vec![]) };
    let mut stmt = conn
        .prepare(&format!(
            "SELECT si.ref_id, si.conversation_id, si.kind, {},
                    c.title, c.platform, c.updated_at, c.created_at
             FROM {} si
             JOIN conversations c ON c.id = si.conversation_id
             WHERE {} AND c.cwd = ?2 AND c.cwd != ''
             ORDER BY {} LIMIT 400",
            tq.snippet_sql(12),
            tq.table(),
            tq.where_sql(1),
            tq.order_sql()
        ))
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query(params![tq.param(), path]).map_err(|e| e.to_string())?;
    let mut hits = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let conversation_id: String = row.get(1).map_err(|e| e.to_string())?;
        if !seen.insert(conversation_id.clone()) { continue; }
        hits.push(SearchHit {
            ref_id: row.get(0).map_err(|e| e.to_string())?,
            conversation_id,
            kind: row.get(2).map_err(|e| e.to_string())?,
            snippet: tq.snippet(row.get(3).map_err(|e| e.to_string())?),
            conversation_title: row.get(4).map_err(|e| e.to_string())?,
            platform: row.get(5).map_err(|e| e.to_string())?,
            updated_at: row.get(6).map_err(|e| e.to_string())?,
            created_at: row.get(7).map_err(|e| e.to_string())?,
        });
    }
    Ok(hits)
}

/// Removes everything belonging to `conversation_id` except the row itself,
/// which the caller deletes afterward. `messages`, `favorites`, and
/// `favorite_tags` all cascade via `ON DELETE CASCADE` FKs (see db.rs), but
/// `search_index` (FTS5 has no FK support) and `embeddings` (no FK defined,
/// keyed by message_id) don't — those need explicit cleanup, mirroring the
/// same cleanup persist_conversations already does when a reimport changes a
/// conversation's content.
fn delete_conversation_dependents(tx: &rusqlite::Transaction, conversation_id: &str) -> Result<(), String> {
    tx.execute(
        "DELETE FROM embeddings WHERE message_id IN (SELECT id FROM messages WHERE conversation_id = ?1)",
        params![conversation_id],
    )
    .map_err(|e| e.to_string())?;
    crate::search::delete_docs(tx, "conversation_id = ?1", params![conversation_id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Same cleanup as `delete_conversation_dependents`, for every conversation in
/// an import batch — but set-based rather than one conversation at a time.
/// `search_index` is an FTS5 table whose `conversation_id` is UNINDEXED, so a
/// targeted delete scans the whole index; running that per conversation makes
/// dropping a large batch quadratic. This clears the batch in one scan each.
fn delete_batch_dependents(tx: &rusqlite::Transaction, batch_id: &str) -> Result<(), String> {
    tx.execute(
        "DELETE FROM embeddings WHERE message_id IN (
             SELECT m.id FROM messages m
             JOIN conversations c ON c.id = m.conversation_id
             WHERE c.import_batch_id = ?1)",
        params![batch_id],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM search_docs WHERE conversation_id IN (
             SELECT id FROM conversations WHERE import_batch_id = ?1)",
        params![batch_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Removes a conversation and everything hanging off it.
pub(crate) fn delete_conversation_rows(tx: &rusqlite::Transaction, id: &str) -> Result<(), String> {
    delete_conversation_dependents(tx, id)?;
    tx.execute("DELETE FROM conversations WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Agent sessions are re-read from disk by every sync; remembering the
/// deletion keeps them from coming back. A manual import from the scan
/// dialog clears it again.
fn exclude_agent_conversations(tx: &rusqlite::Transaction, where_sql: &str, param: &str) -> Result<(), String> {
    tx.execute(
        &format!(
            "INSERT OR IGNORE INTO excluded_conversations (id, excluded_at)
             SELECT id, ?2 FROM conversations
             WHERE {where_sql} AND platform IN ({platforms})",
            platforms = agent_scan::AGENT_PLATFORMS.iter().map(|p| format!("'{p}'")).collect::<Vec<_>>().join(",")
        ),
        params![param, chrono::Utc::now().to_rfc3339()],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn delete_conversation(state: State<DbState>, id: String) -> Result<(), String> {
    let mut conn = state.0.lock().map_err(|e| e.to_string())?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    exclude_agent_conversations(&tx, "id = ?1", &id)?;
    delete_conversation_rows(&tx, &id)?;
    tx.commit().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_import_batches(state: State<DbState>) -> Result<Vec<ImportBatchRow>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT b.id, b.source_file, b.platform, b.imported_at, b.added_count, b.updated_count, b.skipped_count,
                    (SELECT COUNT(*) FROM conversations c WHERE c.import_batch_id = b.id)
             FROM import_batches b
             ORDER BY b.imported_at DESC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok(ImportBatchRow {
                id: row.get(0)?,
                source_file: row.get(1)?,
                platform: row.get(2)?,
                imported_at: row.get(3)?,
                added_count: row.get(4)?,
                updated_count: row.get(5)?,
                skipped_count: row.get(6)?,
                remaining_conversations: row.get(7)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

/// Deletes every conversation still tagged with this batch, then the batch
/// row itself. Returns how many conversations were removed.
#[tauri::command]
pub fn delete_import_batch(state: State<DbState>, batch_id: String) -> Result<i64, String> {
    let mut conn = state.0.lock().map_err(|e| e.to_string())?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;

    let ids: Vec<String> = {
        let mut stmt = tx
            .prepare("SELECT id FROM conversations WHERE import_batch_id = ?1")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![batch_id], |row| row.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?
    };

    exclude_agent_conversations(&tx, "import_batch_id = ?1", &batch_id)?;
    delete_batch_dependents(&tx, &batch_id)?;
    tx.execute(
        "DELETE FROM conversations WHERE import_batch_id = ?1",
        params![batch_id],
    )
    .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM import_batches WHERE id = ?1", params![batch_id])
        .map_err(|e| e.to_string())?;

    tx.commit().map_err(|e| e.to_string())?;
    Ok(ids.len() as i64)
}

// Deduped to one hit per conversation (best bm25 rank kept) so a single
// noisy term doesn't let one conversation flood the results list.
#[tauri::command]
pub fn search_all(
    state: State<DbState>,
    query: String,
    platform: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    min_messages: Option<i64>,
    max_messages: Option<i64>,
    model_filter: Option<String>,
    role: Option<String>,
) -> Result<Vec<SearchHit>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    let plat_filter = platform.unwrap_or_default();
    let df = date_from.unwrap_or_default();
    let dt = date_to.unwrap_or_default();
    let min_msg = min_messages.unwrap_or(0);
    let max_msg = max_messages.unwrap_or(0);
    let model = model_filter.unwrap_or_default();
    let role_filter = role.unwrap_or_default();

    // A pasted conversation id ("cc:<uuid>", a bare session uuid, a ChatGPT
    // id…) isn't in the FTS index, and its ':' even reads as FTS column syntax
    // and fails the MATCH. So ids are matched against conversations.id directly
    // and listed first; the structural filters still apply.
    let mut hits = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if trimmed.len() >= 6 && !trimmed.contains(char::is_whitespace) {
        let model_sql = model_clause("models", 7);
        let sql = format!(
            "SELECT id, title, platform, updated_at, created_at
             FROM conversations
             WHERE INSTR(id, ?1) > 0
               AND (?2 = '' OR platform = ?2)
               AND (?3 = '' OR DATE(COALESCE(updated_at, created_at)) >= ?3)
               AND (?4 = '' OR DATE(COALESCE(updated_at, created_at)) <= ?4)
               AND (?5 = 0 OR message_count >= ?5)
               AND (?6 = 0 OR message_count <= ?6)
               AND {model_sql}
             ORDER BY (id = ?1) DESC, COALESCE(updated_at, created_at) DESC LIMIT 20"
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query(params![trimmed, plat_filter, df, dt, min_msg, max_msg, model])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let conversation_id: String = row.get(0).map_err(|e| e.to_string())?;
            seen.insert(conversation_id.clone());
            hits.push(SearchHit {
                ref_id: conversation_id.clone(),
                snippet: conversation_id.clone(),
                conversation_id,
                kind: "title".to_string(),
                conversation_title: row.get(1).map_err(|e| e.to_string())?,
                platform: row.get(2).map_err(|e| e.to_string())?,
                updated_at: row.get(3).map_err(|e| e.to_string())?,
                created_at: row.get(4).map_err(|e| e.to_string())?,
            });
        }
    }

    let Some(tq) = crate::search::TextQuery::parse(trimmed) else { return Ok(hits) };
    let fts_query = tq.param();
    let snippet_sql = tq.snippet_sql(12);
    let where_text = tq.where_sql(1);
    let order_text = tq.order_sql();
    let table = tq.table();
    // LEFT JOIN messages: si.ref_id is a message id for kind='message' hits and a
    // conversation id for kind='title' hits, so title hits get sender=NULL and are
    // naturally excluded whenever a role filter is active (a title isn't "user
    // input" or "AI output").
    let model_sql = model_clause("c.models", 8);
    let sql = format!(
        "SELECT si.ref_id, si.conversation_id, si.kind, {snippet_sql},
                c.title, c.platform, c.updated_at, c.created_at
         FROM {table} si
         JOIN conversations c ON c.id = si.conversation_id
         LEFT JOIN messages m ON m.id = si.ref_id
         WHERE {where_text}
           AND (?2 = '' OR c.platform = ?2)
           AND (?3 = '' OR DATE(COALESCE(c.updated_at, c.created_at)) >= ?3)
           AND (?4 = '' OR DATE(COALESCE(c.updated_at, c.created_at)) <= ?4)
           AND (?5 = 0 OR c.message_count >= ?5)
           AND (?6 = 0 OR c.message_count <= ?6)
           AND (?7 = '' OR m.sender = ?7)
           AND {model_sql}
         ORDER BY {order_text} LIMIT 400"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let mut rows = match stmt.query(params![fts_query, plat_filter, df, dt, min_msg, max_msg, role_filter, model]) {
        Ok(rows) => rows,
        // The query wasn't valid FTS syntax (e.g. "cc:<uuid>") but did match an id.
        Err(_) if !hits.is_empty() => return Ok(hits),
        Err(e) => return Err(e.to_string()),
    };
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => break,
            Err(_) if !hits.is_empty() => break,
            Err(e) => return Err(e.to_string()),
        };
        let conversation_id: String = row.get(1).map_err(|e| e.to_string())?;
        if !seen.insert(conversation_id.clone()) { continue; }
        hits.push(SearchHit {
            ref_id: row.get(0).map_err(|e| e.to_string())?,
            conversation_id,
            kind: row.get(2).map_err(|e| e.to_string())?,
            snippet: tq.snippet(row.get(3).map_err(|e| e.to_string())?),
            conversation_title: row.get(4).map_err(|e| e.to_string())?,
            platform: row.get(5).map_err(|e| e.to_string())?,
            updated_at: row.get(6).map_err(|e| e.to_string())?,
            created_at: row.get(7).map_err(|e| e.to_string())?,
        });
        if hits.len() >= 100 { break; }
    }
    Ok(hits)
}

fn load_tags_for_favorite(conn: &rusqlite::Connection, favorite_id: &str) -> Result<Vec<TagRow>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT t.id, t.name, t.color FROM tags t
             JOIN favorite_tags ft ON ft.tag_id = t.id
             WHERE ft.favorite_id = ?1 ORDER BY t.name",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query(params![favorite_id]).map_err(|e| e.to_string())?;
    let mut tags = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        tags.push(TagRow {
            id: row.get(0).map_err(|e| e.to_string())?,
            name: row.get(1).map_err(|e| e.to_string())?,
            color: row.get(2).map_err(|e| e.to_string())?,
        });
    }
    Ok(tags)
}

fn get_or_create_tag(conn: &rusqlite::Connection, name: &str) -> Result<i64, String> {
    conn.execute(
        "INSERT INTO tags (name) VALUES (?1) ON CONFLICT(name) DO NOTHING",
        params![name],
    )
    .map_err(|e| e.to_string())?;
    conn.query_row("SELECT id FROM tags WHERE name = ?1", params![name], |r| r.get(0))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_favorite(
    state: State<DbState>,
    conversation_id: String,
    message_id: Option<String>,
    selected_text: String,
    note: Option<String>,
    tag_names: Vec<String>,
) -> Result<FavoriteRow, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let id = Uuid::new_v4().to_string();
    let now = chrono::Utc::now().to_rfc3339();
    let note = note.unwrap_or_default();

    conn.execute(
        "INSERT INTO favorites (id, conversation_id, message_id, selected_text, note, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, conversation_id, message_id, selected_text, note, now],
    )
    .map_err(|e| e.to_string())?;

    let mut names = tag_names;
    if names.is_empty() {
        names = keywords::extract_keywords(&selected_text, 3);
    }
    for name in &names {
        let tag_id = get_or_create_tag(&conn, name)?;
        conn.execute(
            "INSERT OR IGNORE INTO favorite_tags (favorite_id, tag_id) VALUES (?1, ?2)",
            params![id, tag_id],
        )
        .map_err(|e| e.to_string())?;
    }

    let title: String = conn
        .query_row(
            "SELECT title FROM conversations WHERE id = ?1",
            params![conversation_id],
            |r| r.get(0),
        )
        .unwrap_or_default();

    Ok(FavoriteRow {
        id: id.clone(),
        conversation_id,
        conversation_title: title,
        message_id,
        selected_text,
        note,
        created_at: now,
        tags: load_tags_for_favorite(&conn, &id)?,
    })
}

#[tauri::command]
pub fn list_favorites(state: State<DbState>, tag_id: Option<i64>) -> Result<Vec<FavoriteRow>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;

    let mut stmt = if tag_id.is_some() {
        conn.prepare(
            "SELECT f.id, f.conversation_id, c.title, f.message_id, f.selected_text, f.note, f.created_at
             FROM favorites f JOIN conversations c ON c.id = f.conversation_id
             JOIN favorite_tags ft ON ft.favorite_id = f.id
             WHERE ft.tag_id = ?1
             ORDER BY f.created_at DESC",
        )
    } else {
        conn.prepare(
            "SELECT f.id, f.conversation_id, c.title, f.message_id, f.selected_text, f.note, f.created_at
             FROM favorites f JOIN conversations c ON c.id = f.conversation_id
             ORDER BY f.created_at DESC",
        )
    }
    .map_err(|e| e.to_string())?;

    let mut rows = if let Some(tid) = tag_id {
        stmt.query(params![tid])
    } else {
        stmt.query([])
    }
    .map_err(|e| e.to_string())?;

    let mut favorites = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let fav_id: String = row.get(0).map_err(|e| e.to_string())?;
        favorites.push(FavoriteRow {
            id: fav_id.clone(),
            conversation_id: row.get(1).map_err(|e| e.to_string())?,
            conversation_title: row.get(2).map_err(|e| e.to_string())?,
            message_id: row.get(3).map_err(|e| e.to_string())?,
            selected_text: row.get(4).map_err(|e| e.to_string())?,
            note: row.get(5).map_err(|e| e.to_string())?,
            created_at: row.get(6).map_err(|e| e.to_string())?,
            tags: vec![],
        });
    }
    drop(rows);
    drop(stmt);
    for fav in favorites.iter_mut() {
        fav.tags = load_tags_for_favorite(&conn, &fav.id)?;
    }
    Ok(favorites)
}

#[tauri::command]
pub fn delete_favorite(state: State<DbState>, id: String) -> Result<(), String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM favorites WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn list_tags(state: State<DbState>) -> Result<Vec<TagRow>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, name, color FROM tags ORDER BY name")
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut tags = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        tags.push(TagRow {
            id: row.get(0).map_err(|e| e.to_string())?,
            name: row.get(1).map_err(|e| e.to_string())?,
            color: row.get(2).map_err(|e| e.to_string())?,
        });
    }
    Ok(tags)
}

#[tauri::command]
pub fn create_tag(state: State<DbState>, name: String, color: Option<String>) -> Result<TagRow, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let color = color.unwrap_or_else(|| "#6366f1".to_string());
    conn.execute(
        "INSERT INTO tags (name, color) VALUES (?1, ?2) ON CONFLICT(name) DO NOTHING",
        params![name, color],
    )
    .map_err(|e| e.to_string())?;
    let (id, color): (i64, String) = conn
        .query_row("SELECT id, color FROM tags WHERE name = ?1", params![name], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .map_err(|e| e.to_string())?;
    Ok(TagRow { id, name, color })
}

#[tauri::command]
pub fn set_favorite_tags(state: State<DbState>, favorite_id: String, tag_names: Vec<String>) -> Result<Vec<TagRow>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM favorite_tags WHERE favorite_id = ?1", params![favorite_id])
        .map_err(|e| e.to_string())?;
    for name in &tag_names {
        let trimmed = name.trim();
        if trimmed.is_empty() { continue; }
        let tag_id = get_or_create_tag(&conn, trimmed)?;
        conn.execute(
            "INSERT OR IGNORE INTO favorite_tags (favorite_id, tag_id) VALUES (?1, ?2)",
            params![favorite_id, tag_id],
        )
        .map_err(|e| e.to_string())?;
    }
    load_tags_for_favorite(&conn, &favorite_id)
}

#[tauri::command]
pub fn suggest_tags(text: String) -> Vec<String> {
    keywords::extract_keywords(&text, 5)
}

#[tauri::command]
pub fn auto_organize_favorites(state: State<DbState>) -> Result<i64, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT f.id, f.selected_text FROM favorites f
             WHERE NOT EXISTS (SELECT 1 FROM favorite_tags ft WHERE ft.favorite_id = f.id)",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut targets: Vec<(String, String)> = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        targets.push((
            row.get(0).map_err(|e| e.to_string())?,
            row.get(1).map_err(|e| e.to_string())?,
        ));
    }
    drop(rows);
    drop(stmt);

    let mut count = 0i64;
    for (fav_id, text) in targets {
        let kws = keywords::extract_keywords(&text, 3);
        if kws.is_empty() { continue; }
        for kw in &kws {
            let tag_id = get_or_create_tag(&conn, kw)?;
            conn.execute(
                "INSERT OR IGNORE INTO favorite_tags (favorite_id, tag_id) VALUES (?1, ?2)",
                params![fav_id, tag_id],
            )
            .map_err(|e| e.to_string())?;
        }
        count += 1;
    }
    Ok(count)
}

#[tauri::command]
pub fn search_favorites(state: State<DbState>, query: String) -> Result<Vec<FavoriteRow>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(vec![]);
    }
    let pattern = format!("%{}%", trimmed.to_lowercase());
    let mut stmt = conn
        .prepare(
            "SELECT f.id, f.conversation_id, c.title, f.message_id, f.selected_text, f.note, f.created_at
             FROM favorites f JOIN conversations c ON c.id = f.conversation_id
             WHERE LOWER(f.selected_text) LIKE ?1
                OR LOWER(f.note)          LIKE ?1
                OR LOWER(c.title)         LIKE ?1
             ORDER BY f.created_at DESC
             LIMIT 30",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query(params![pattern]).map_err(|e| e.to_string())?;
    let mut favorites = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        favorites.push(FavoriteRow {
            id:                 row.get(0).map_err(|e| e.to_string())?,
            conversation_id:    row.get(1).map_err(|e| e.to_string())?,
            conversation_title: row.get(2).map_err(|e| e.to_string())?,
            message_id:         row.get(3).map_err(|e| e.to_string())?,
            selected_text:      row.get(4).map_err(|e| e.to_string())?,
            note:               row.get(5).map_err(|e| e.to_string())?,
            created_at:         row.get(6).map_err(|e| e.to_string())?,
            tags:               vec![],
        });
    }
    drop(rows);
    drop(stmt);
    for fav in favorites.iter_mut() {
        fav.tags = load_tags_for_favorite(&conn, &fav.id)?;
    }
    Ok(favorites)
}

// Fix timestamps for all conversations using actual message timestamps
#[tauri::command]
pub fn fix_conversation_timestamps(state: State<DbState>) -> Result<i64, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let updated = conn.execute(
        "UPDATE conversations
         SET
           created_at = COALESCE(
             created_at,
             (SELECT MIN(m.created_at) FROM messages m WHERE m.conversation_id = conversations.id AND m.created_at IS NOT NULL)
           ),
           updated_at = COALESCE(
             (SELECT m.created_at FROM messages m
              WHERE m.conversation_id = conversations.id AND m.created_at IS NOT NULL
              ORDER BY m.seq DESC LIMIT 1),
             updated_at
           )
         WHERE EXISTS (SELECT 1 FROM messages m WHERE m.conversation_id = conversations.id)",
        [],
    )
    .map_err(|e| e.to_string())?;
    Ok(updated as i64)
}

// ─── Embedding / semantic-search commands ────────────────────────────────────

#[tauri::command]
pub async fn test_embed_connection(
    api_url: String,
    model: String,
    api_key: String,
) -> Result<String, String> {
    let vecs = embed::call_embed_api(&api_url, &model, &api_key, vec!["连接测试".to_string()]).await?;
    let dim = vecs.first().map(|v| v.len()).unwrap_or(0);
    Ok(format!("连接成功，向量维度 {dim}"))
}

#[tauri::command]
pub fn get_setting(state: State<DbState>, key: String) -> Result<Option<String>, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    Ok(conn
        .query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0))
        .ok())
}

#[tauri::command]
pub fn set_setting(state: State<DbState>, key: String, value: String) -> Result<(), String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub fn get_embedding_stats(state: State<DbState>) -> Result<EmbeddingStats, String> {
    let conn = state.0.lock().map_err(|e| e.to_string())?;
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages WHERE length(text) > 10", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let indexed: i64 = conn
        .query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let model: Option<String> = conn
        .query_row("SELECT model FROM embeddings LIMIT 1", [], |r| r.get(0))
        .ok();
    Ok(EmbeddingStats { total_messages: total, indexed_messages: indexed, model })
}

#[derive(Serialize, Clone)]
struct EmbedProgress {
    current: usize,
    total: usize,
}

#[tauri::command]
pub async fn generate_embeddings(
    app: tauri::AppHandle,
    state: tauri::State<'_, DbState>,
    api_url: String,
    model: String,
    api_key: String,
) -> Result<EmbeddingStats, String> {
    const BATCH: usize = 16;
    const MAX_CHARS: usize = 2000;

    // Collect unindexed messages without holding the lock across awaits
    let unindexed: Vec<(String, String)> = {
        let conn = state.0.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT m.id, m.text FROM messages m
                 LEFT JOIN embeddings e ON e.message_id = m.id
                 WHERE e.message_id IS NULL AND length(m.text) > 10",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let id: String = row.get(0).map_err(|e| e.to_string())?;
            let text: String = row.get(1).map_err(|e| e.to_string())?;
            // Truncate to avoid token-limit errors
            let truncated = if text.len() > MAX_CHARS {
                text.chars().take(MAX_CHARS).collect()
            } else {
                text
            };
            out.push((id, truncated));
        }
        out
        // MutexGuard dropped here
    };

    let total = unindexed.len();
    let mut done = 0usize;

    for chunk in unindexed.chunks(BATCH) {
        let texts: Vec<String> = chunk.iter().map(|(_, t)| t.clone()).collect();
        let ids: Vec<String> = chunk.iter().map(|(id, _)| id.clone()).collect();

        // API call — no lock held
        let vecs = embed::call_embed_api(&api_url, &model, &api_key, texts).await?;

        // Store in DB — hold lock briefly
        {
            let mut conn = state.0.lock().map_err(|e| e.to_string())?;
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            for (id, vec) in ids.iter().zip(vecs.iter()) {
                let blob = embed::vec_to_blob(vec);
                tx.execute(
                    "INSERT OR REPLACE INTO embeddings (message_id, model, vec) VALUES (?1, ?2, ?3)",
                    params![id, model, blob],
                )
                .map_err(|e| e.to_string())?;
            }
            tx.commit().map_err(|e| e.to_string())?;
            // MutexGuard dropped here
        }

        done += vecs.len();
        app.emit("embed:progress", EmbedProgress { current: done, total }).ok();
    }

    get_embedding_stats(state)
}

#[tauri::command]
pub async fn semantic_search(
    state: tauri::State<'_, DbState>,
    query: String,
    api_url: String,
    model: String,
    api_key: String,
    limit: usize,
    platform: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    min_messages: Option<i64>,
    max_messages: Option<i64>,
    model_filter: Option<String>,
    role: Option<String>,
) -> Result<Vec<SearchHit>, String> {
    if query.trim().is_empty() {
        return Ok(vec![]);
    }
    let plat_filter = platform.unwrap_or_default();
    let df = date_from.unwrap_or_default();
    let dt = date_to.unwrap_or_default();
    let min_msg = min_messages.unwrap_or(0);
    let max_msg = max_messages.unwrap_or(0);
    // Named apart from `model` (the embedding model) — this is the filter on
    // which model produced the conversation.
    let conv_model = model_filter.unwrap_or_default();
    let role_filter = role.unwrap_or_default();

    // 1. Embed the query — no lock held during network call
    let vecs = embed::call_embed_api(&api_url, &model, &api_key, vec![query]).await?;
    let query_vec = vecs.into_iter().next().ok_or("无嵌入结果".to_string())?;

    // 2. Load embeddings, restricted to the requested sender — hold lock briefly
    let candidates: Vec<(String, String, Vec<f32>)> = {
        let conn = state.0.lock().map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT e.message_id, m.conversation_id, e.vec
                 FROM embeddings e JOIN messages m ON m.id = e.message_id
                 WHERE (?1 = '' OR m.sender = ?1)",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![role_filter]).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let msg_id: String = row.get(0).map_err(|e| e.to_string())?;
            let conv_id: String = row.get(1).map_err(|e| e.to_string())?;
            let blob: Vec<u8> = row.get(2).map_err(|e| e.to_string())?;
            out.push((msg_id, conv_id, embed::blob_to_vec(&blob)));
        }
        out
        // MutexGuard dropped here
    };

    if candidates.is_empty() {
        return Ok(vec![]);
    }

    // 3. Score and rank — pure computation, no I/O
    let mut scored: Vec<(f32, String, String)> = candidates
        .into_iter()
        .map(|(msg_id, conv_id, vec)| (embed::cosine_sim(&query_vec, &vec), msg_id, conv_id))
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    // 4. Deduplicate by conversation and fetch metadata
    let mut hits = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let conn = state.0.lock().map_err(|e| e.to_string())?;
    for (sim, msg_id, conv_id) in scored {
        if hits.len() >= limit { break; }
        if seen.contains(&conv_id) { continue; }

        #[allow(clippy::type_complexity)]
        let row: Option<(String, String, String, Option<String>, Option<String>, i64)> = conn
            .query_row(
                &format!(
                    "SELECT m.text, c.title, c.platform, c.updated_at, c.created_at, c.message_count
                     FROM messages m JOIN conversations c ON c.id = m.conversation_id
                     WHERE m.id = ?1
                       AND (?2 = '' OR c.platform = ?2)
                       AND (?3 = '' OR DATE(COALESCE(c.updated_at, c.created_at)) >= ?3)
                       AND (?4 = '' OR DATE(COALESCE(c.updated_at, c.created_at)) <= ?4)
                       AND (?5 = 0 OR c.message_count >= ?5)
                       AND (?6 = 0 OR c.message_count <= ?6)
                       AND {}",
                    model_clause("c.models", 7)
                ),
                params![msg_id, plat_filter, df, dt, min_msg, max_msg, conv_model],
                |r| {
                    Ok((
                        r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?,
                    ))
                },
            )
            .ok();

        let Some((text, title, platform, updated_at, created_at, _message_count)) = row else { continue };
        if !seen.insert(conv_id.clone()) { continue; }

        let snippet: String = text.chars().take(140).collect();
        let snippet = if text.chars().count() > 140 {
            format!("{snippet}…")
        } else {
            snippet
        };
        hits.push(SearchHit {
            ref_id: msg_id,
            conversation_id: conv_id,
            kind: format!("semantic:{:.2}", sim),
            snippet,
            conversation_title: title,
            platform,
            updated_at,
            created_at,
        });
    }

    Ok(hits)
}

// ─── Resume CC / Codex session in terminal ───────────────────────────────────

/// One entry in the "terminal app" dropdown. `label` is the product/binary
/// name (never translated); `mode` tells the frontend which localized suffix
/// to append — "window" = new window, "tab" = new tab in the current window,
/// "default" = the auto-detect entry.
#[derive(Serialize)]
pub struct TerminalOption {
    pub value: String,
    pub label: String,
    pub mode: String,
}

/// Everything the frontend needs to build a resume command that is both
/// runnable here and pasteable into the user's own terminal.
#[derive(Serialize)]
pub struct TerminalEnv {
    /// "macos" | "windows" | "linux" | "other"
    pub platform: String,
    /// Shell dialect the command must be written in: "posix" | "powershell" | "cmd".
    /// Decides how env-var prefixes and `cd` are spelled.
    pub shell: String,
    pub preferred: String,
    pub options: Vec<TerminalOption>,
}

fn opt(value: &str, label: &str, mode: &str) -> TerminalOption {
    TerminalOption { value: value.into(), label: label.into(), mode: mode.into() }
}

/// Is `exe` reachable on PATH? Used to hide terminals that aren't installed.
/// Note this is unreliable for GUI-launched macOS apps (they inherit a minimal
/// PATH), so it is only consulted on Windows and Linux.
fn on_path(exe: &str) -> bool {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat", ""] } else { &[""] };
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                exts.iter().any(|ext| dir.join(format!("{exe}{ext}")).is_file())
            })
        })
        .unwrap_or(false)
}

/// Linux terminals we know how to drive, in auto-detect preference order.
/// `(binary, supports a "new tab in existing window" flag)`
const LINUX_TERMINALS: &[(&str, bool)] = &[
    ("gnome-terminal", true),
    ("konsole", true),
    ("xfce4-terminal", true),
    ("tilix", true),
    ("kitty", false),
    ("wezterm", false),
    ("alacritty", false),
    ("x-terminal-emulator", false),
    ("xterm", false),
];

/// macOS terminals offered only when their app bundle is installed:
/// `(option value, label, bundle name)`.
const MAC_EXTRA_TERMINALS: &[(&str, &str, &str)] = &[
    ("ghostty", "Ghostty", "Ghostty"),
    ("wezterm", "WezTerm", "WezTerm"),
    ("kitty", "kitty", "kitty"),
    ("warp", "Warp", "Warp"),
    ("alacritty", "Alacritty", "Alacritty"),
];

fn mac_app_installed(bundle: &str) -> bool {
    let app = format!("{bundle}.app");
    let mut roots = vec![std::path::PathBuf::from("/Applications")];
    roots.extend(dirs::home_dir().map(|h| h.join("Applications")));
    roots.iter().any(|r| r.join(&app).is_dir())
}

fn terminal_options() -> Vec<TerminalOption> {
    if cfg!(target_os = "macos") {
        let mut out = vec![
            opt("terminal", "Terminal.app", "window"),
            opt("iterm2", "iTerm2", "window"),
            opt("iterm2_tab", "iTerm2", "tab"),
        ];
        for (value, label, bundle) in MAC_EXTRA_TERMINALS {
            if mac_app_installed(bundle) {
                out.push(opt(value, label, "window"));
            }
        }
        return out;
    }
    if cfg!(target_os = "windows") {
        let mut out = Vec::new();
        if on_path("wt") {
            out.push(opt("wt", "Windows Terminal", "window"));
            out.push(opt("wt_tab", "Windows Terminal", "tab"));
        }
        if on_path("pwsh") {
            out.push(opt("pwsh", "PowerShell 7", "window"));
        }
        out.push(opt("powershell", "Windows PowerShell", "window"));
        out.push(opt("cmd", "cmd.exe", "window"));
        return out;
    }
    if cfg!(target_os = "linux") {
        let mut out = vec![opt("auto", "", "default")];
        for (bin, tabs) in LINUX_TERMINALS {
            if !on_path(bin) {
                continue;
            }
            out.push(opt(bin, bin, "window"));
            if *tabs {
                out.push(opt(&format!("{bin}_tab"), bin, "tab"));
            }
        }
        return out;
    }
    Vec::new()
}

fn default_terminal() -> String {
    if cfg!(target_os = "macos") {
        "terminal".into()
    } else if cfg!(target_os = "windows") {
        if on_path("wt") { "wt".into() } else { "powershell".into() }
    } else {
        "auto".into()
    }
}

/// Only cmd.exe needs its own dialect; Windows Terminal and both PowerShells
/// run the command through PowerShell, everything else is POSIX.
fn shell_dialect(preferred: &str) -> &'static str {
    if cfg!(target_os = "windows") {
        if preferred == "cmd" { "cmd" } else { "powershell" }
    } else {
        "posix"
    }
}

fn read_preferred_terminal(state: &State<DbState>) -> String {
    let stored = state.0.lock().ok().and_then(|conn| {
        conn.query_row(
            "SELECT value FROM settings WHERE key = 'preferred_terminal'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
    });
    match stored {
        Some(v) if !v.trim().is_empty() => v,
        _ => default_terminal(),
    }
}

/// Host platform, shell dialect, and the terminal apps actually available here.
/// The stored preference, or this host's default when it names a terminal that
/// doesn't exist here — settings copied from another machine (or an app that
/// has since been uninstalled) would otherwise silently fail to launch.
fn resolve_terminal(state: &State<DbState>, options: &[TerminalOption]) -> String {
    let preferred = read_preferred_terminal(state);
    if options.iter().any(|o| o.value == preferred) {
        preferred
    } else {
        default_terminal()
    }
}

#[tauri::command]
pub fn terminal_env(state: State<DbState>) -> Result<TerminalEnv, String> {
    let options = terminal_options();
    let preferred = resolve_terminal(&state, &options);
    let platform = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "other"
    };
    Ok(TerminalEnv {
        platform: platform.into(),
        shell: shell_dialect(&preferred).into(),
        preferred,
        options,
    })
}

/// Reveal the SQLite database in the system file manager (Finder / Explorer),
/// so users can back it up or inspect it. Falls back to opening the data
/// directory itself if the db file can't be selected.
#[tauri::command]
pub fn reveal_data_dir(app: tauri::AppHandle) -> Result<String, String> {
    use tauri_plugin_opener::OpenerExt;
    let data_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let db_file = crate::db::db_path(&data_dir);
    let opener = app.opener();
    if db_file.exists() && opener.reveal_item_in_dir(&db_file).is_ok() {
        return Ok(db_file.to_string_lossy().into_owned());
    }
    opener
        .open_path(data_dir.to_string_lossy(), None::<&str>)
        .map_err(|e| e.to_string())?;
    Ok(data_dir.to_string_lossy().into_owned())
}

/// Reveal the file a conversation was imported from (agent session transcript
/// or export ZIP) in the system file manager.
#[tauri::command]
pub fn reveal_conversation_source(app: tauri::AppHandle, state: State<DbState>, id: String) -> Result<String, String> {
    use tauri_plugin_opener::OpenerExt;
    let path: String = {
        let conn = state.0.lock().map_err(|e| e.to_string())?;
        conn.query_row("SELECT source_path FROM conversations WHERE id = ?1", params![id], |r| r.get(0))
            .map_err(|e| e.to_string())?
    };
    if path.is_empty() {
        return Err("source path unknown".to_string());
    }
    if !std::path::Path::new(&path).exists() {
        return Err(format!("file no longer exists: {path}"));
    }
    app.opener().reveal_item_in_dir(&path).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Open a terminal and run `command` (e.g. `claude --resume <id>`) inside it.
/// `command` is expected to already be written in the dialect `terminal_env`
/// reported; `cwd` is applied by the terminal itself, not by string-prefixing.
#[tauri::command]
pub fn launch_resume_terminal(
    state: State<DbState>,
    command: String,
    cwd: Option<String>,
) -> Result<(), String> {
    if command.trim().is_empty() {
        return Err("Resume command is empty".to_string());
    }
    let preferred = resolve_terminal(&state, &terminal_options());
    let dir = cwd.filter(|d| !d.trim().is_empty());

    #[cfg(target_os = "macos")]
    {
        return launch_macos(&preferred, &command, dir.as_deref());
    }
    #[cfg(target_os = "windows")]
    {
        return launch_windows(&preferred, &command, dir.as_deref());
    }
    #[cfg(target_os = "linux")]
    {
        return launch_linux(&preferred, &command, dir.as_deref());
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = (preferred, dir);
        Err("Terminal resume is not supported on this platform".to_string())
    }
}

/// A resume command for one conversation, as the reader shows it: `cmd` is
/// what `launch_resume_terminal` runs (with `cwd` applied by the terminal),
/// `full` the same with the `cd` spelled out, for pasting into a shell.
#[derive(Serialize, Debug, PartialEq)]
pub struct ResumeCommand {
    pub cmd: String,
    pub cwd: Option<String>,
    pub full: String,
}

const PROXY_VARS: [&str; 3] = ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"];

/// Build the command that reopens a session in its agent's CLI, written in
/// `shell` ("posix" | "powershell" | "cmd"). `extra_args` are the user's
/// per-agent flags from the terminal settings; `fork` starts a new Claude Code
/// session branched off this one instead of continuing it. None when the
/// platform has no resume command.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_resume_command(
    platform: &str,
    id: &str,
    source_path: &str,
    cwd: &str,
    proxy: &str,
    extra_args: &str,
    shell: &str,
    fork: bool,
) -> Option<ResumeCommand> {
    let (_, base) = crate::agents_more::resume_command(platform, id, source_path, fork)?;
    let proxy = proxy.trim();
    let prefix = if proxy.is_empty() {
        String::new()
    } else if shell == "powershell" {
        PROXY_VARS.iter().map(|v| format!("$env:{v}='{}'; ", proxy.replace('\'', "''"))).collect()
    } else if shell == "cmd" {
        PROXY_VARS.iter().map(|v| format!("set \"{v}={proxy}\" && ")).collect()
    } else {
        format!("{} ", PROXY_VARS.iter().map(|v| format!("{v}={proxy}")).collect::<Vec<_>>().join(" "))
    };
    let extra = extra_args.trim();
    let cmd = if extra.is_empty() { format!("{prefix}{base}") } else { format!("{prefix}{base} {extra}") };
    let cwd = Some(cwd.trim()).filter(|c| !c.is_empty()).map(String::from);
    let full = match cwd.as_deref() {
        None => cmd.clone(),
        Some(d) if shell == "powershell" => format!("cd '{}'; {cmd}", d.replace('\'', "''")),
        Some(d) if shell == "cmd" => format!("cd /d \"{d}\" && {cmd}"),
        Some(d) => format!("cd '{}' && {cmd}", d.replace('\'', r"'\''")),
    };
    Some(ResumeCommand { cmd, cwd, full })
}

/// The resume command for conversation `id`, built from the stored session
/// and the terminal settings (proxy, per-agent extra args, shell dialect).
/// `fork` = Claude Code's `--fork-session`. Null when it can't be resumed.
#[tauri::command]
pub fn resume_command(state: State<DbState>, id: String, fork: Option<bool>) -> Result<Option<ResumeCommand>, String> {
    let (platform, source_path, cwd, proxy, extra) = {
        let conn = state.0.lock().map_err(|e| e.to_string())?;
        let row: Option<(String, String, String, String)> = conn
            .query_row(
                "SELECT platform, source_path, cwd, summary FROM conversations WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();
        let Some((platform, source_path, cwd, summary)) = row else { return Ok(None) };
        let setting = |key: &str| -> String {
            conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0)).unwrap_or_default()
        };
        let extra = match platform.as_str() {
            "claude-code" => setting("claude_code_args"),
            "codex" => setting("codex_args"),
            _ => String::new(),
        };
        // Rows imported before the cwd column existed keep it in `summary`.
        let cwd = if cwd.is_empty() && summary.starts_with('/') { summary } else { cwd };
        (platform, source_path, cwd, setting("resume_proxy"), extra)
    };
    let shell = shell_dialect(&resolve_terminal(&state, &terminal_options()));
    Ok(build_resume_command(&platform, &id, &source_path, &cwd, &proxy, &extra, shell, fork.unwrap_or(false)))
}

// Unused on Windows, which quotes via raw_arg / native argv instead.
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn shell_escape_single(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

// ─── macOS ───────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
fn launch_macos(preferred: &str, command: &str, cwd: Option<&str>) -> Result<(), String> {
    // Terminal.app / iTerm take a command string, not an argv + cwd, so the
    // directory has to ride along as a `cd`.
    let full_cmd = match cwd {
        Some(dir) => format!("cd {} && {command}", shell_escape_single(dir)),
        None => command.to_string(),
    };
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    match preferred {
        "iterm2_tab" => launch_iterm(&full_cmd, true),
        "iterm2" | "iterm" => launch_iterm(&full_cmd, false),
        // The rest take the directory as its own argument, so it is never
        // re-parsed by a shell.
        "ghostty" => launch_open("Ghostty", &ghostty_args(command, cwd)),
        "wezterm" => launch_open("WezTerm", &wezterm_args(command, cwd, &shell)),
        "kitty" => launch_open("kitty", &kitty_args(command, cwd, &shell)),
        "alacritty" => launch_open("Alacritty", &alacritty_args(command, cwd, &shell)),
        "warp" => launch_warp(command, cwd),
        _ => launch_macos_terminal(&full_cmd),
    }
}

/// Run the command in a login shell (a GUI-launched app has a minimal PATH,
/// so the agent's binary is often only found through the user's profile) and
/// keep that shell open after the agent exits, as Terminal.app does.
#[cfg(any(target_os = "macos", test))]
fn mac_inner(command: &str, shell: &str) -> Vec<String> {
    vec![shell.to_string(), "-l".into(), "-c".into(), format!("{command}; exec {shell} -l")]
}

/// `open -na Ghostty --args …`. Ghostty starts its shell through
/// `/usr/bin/login`, which mangles a multi-word `-e` argv, so the command is
/// typed into the new shell as startup input (`--input=raw:…`) instead.
#[cfg(any(target_os = "macos", test))]
fn ghostty_args(command: &str, cwd: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> =
        vec!["-na".into(), "Ghostty".into(), "--args".into(), "--quit-after-last-window-closed=true".into()];
    if let Some(dir) = cwd {
        args.push(format!("--working-directory={dir}"));
    }
    let mut input = String::from("raw:");
    for ch in command.chars() {
        match ch {
            '\\' => input.push_str("\\\\"),
            '\n' => input.push_str("\\n"),
            '\r' => input.push_str("\\r"),
            c => input.push(c),
        }
    }
    input.push_str("\\n");
    args.push(format!("--input={input}"));
    args
}

/// `open -na WezTerm --args start --cwd <dir> -- <shell> -l -c …`
#[cfg(any(target_os = "macos", test))]
fn wezterm_args(command: &str, cwd: Option<&str>, shell: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["-na".into(), "WezTerm".into(), "--args".into(), "start".into()];
    if let Some(dir) = cwd {
        args.extend(["--cwd".into(), dir.to_string()]);
    }
    args.push("--".into());
    args.extend(mac_inner(command, shell));
    args
}

/// `open -na kitty --args --directory <dir> <shell> -l -c …`
#[cfg(any(target_os = "macos", test))]
fn kitty_args(command: &str, cwd: Option<&str>, shell: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["-na".into(), "kitty".into(), "--args".into()];
    if let Some(dir) = cwd {
        args.extend(["--directory".into(), dir.to_string()]);
    }
    args.extend(mac_inner(command, shell));
    args
}

/// `open -na Alacritty --args --working-directory <dir> -e <shell> -l -c …`
#[cfg(any(target_os = "macos", test))]
fn alacritty_args(command: &str, cwd: Option<&str>, shell: &str) -> Vec<String> {
    let mut args: Vec<String> = vec!["-na".into(), "Alacritty".into(), "--args".into()];
    if let Some(dir) = cwd {
        args.extend(["--working-directory".into(), dir.to_string()]);
    }
    args.push("-e".into());
    args.extend(mac_inner(command, shell));
    args
}

/// Warp has no "run this command" flag; it opens a new tab on a path, and a
/// path to an executable script runs it. The script deletes itself first.
#[cfg(any(target_os = "macos", test))]
fn warp_script(command: &str) -> String {
    format!("#!/bin/sh\nrm -- \"$0\"\nexec env {command}\n")
}

#[cfg(any(target_os = "macos", test))]
fn warp_url(script: &str) -> String {
    let mut out = String::from("warp://action/new_tab?path=");
    for b in script.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn launch_open(app: &str, args: &[String]) -> Result<(), String> {
    if std::env::var("APP_SANDBOX_CONTAINER_ID").is_ok() {
        return Err("Terminal launch blocked in App Sandbox".to_string());
    }
    let status = std::process::Command::new("open")
        .args(args)
        .status()
        .map_err(|e| format!("Failed to launch {app}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Failed to launch {app}. Make sure it is installed."))
    }
}

/// The tab opens in the script's folder, so the script is written into the
/// session's working directory (or the home folder when there is none).
#[cfg(target_os = "macos")]
fn launch_warp(command: &str, cwd: Option<&str>) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var("APP_SANDBOX_CONTAINER_ID").is_ok() {
        return Err("Terminal launch blocked in App Sandbox".to_string());
    }
    let dir = match cwd {
        Some(d) => std::path::PathBuf::from(d),
        None => dirs::home_dir().ok_or("No home directory")?,
    };
    let script = dir.join(format!(".chatfinder-resume-{}.sh", Uuid::new_v4()));
    std::fs::write(&script, warp_script(command)).map_err(|e| format!("Failed to write Warp launch script: {e}"))?;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    let url = warp_url(&script.to_string_lossy());
    launch_open("Warp", &["-a".to_string(), "Warp".to_string(), url])
}

#[cfg(target_os = "macos")]
fn escape_osascript(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(target_os = "macos")]
fn launch_macos_terminal(command: &str) -> Result<(), String> {
    // In App Sandbox (MAS / sandbox test builds) the kernel blocks child
    // process spawning, so osascript can activate Terminal but "do script"
    // is denied and the command never runs.  Detect the sandbox by the
    // container env var and bail early so the JS clipboard fallback fires.
    if std::env::var("APP_SANDBOX_CONTAINER_ID").is_ok() {
        return Err("Terminal launch blocked in App Sandbox".to_string());
    }
    let escaped = escape_osascript(command);
    let script = format!(
        r#"tell application "Terminal"
    activate
    do script "{escaped}"
end tell"#
    );
    std::process::Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .status()
        .map_err(|e| format!("Failed to launch Terminal: {e}"))?;
    Ok(())
}

/// `reuse_window`: open a new tab in the frontmost iTerm window instead of a
/// brand-new window (falls back to a new window when iTerm has none open).
#[cfg(target_os = "macos")]
fn launch_iterm(command: &str, reuse_window: bool) -> Result<(), String> {
    if std::env::var("APP_SANDBOX_CONTAINER_ID").is_ok() {
        return Err("Terminal launch blocked in App Sandbox".to_string());
    }
    let escaped = escape_osascript(command);
    let open_target = if reuse_window {
        r#"if (count of windows) = 0 then
        create window with default profile
    else
        tell current window to create tab with default profile
    end if"#
    } else {
        "create window with default profile"
    };
    let script = format!(
        r#"tell application "iTerm"
    activate
    {open_target}
    tell current session of current window
        write text "{escaped}"
    end tell
end tell"#
    );
    std::process::Command::new("osascript")
        .arg("-e")
        .arg(&script)
        .status()
        .map_err(|e| format!("Failed to launch iTerm: {e}"))?;
    Ok(())
}

// ─── Windows ─────────────────────────────────────────────────────────────────

#[cfg(target_os = "windows")]
fn launch_windows(preferred: &str, command: &str, cwd: Option<&str>) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    // A GUI process has no console to inherit, so the shell must be given a
    // fresh one; wt.exe draws its own window and wants no console at all.
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd;
    match preferred {
        "wt" | "wt_tab" => {
            cmd = std::process::Command::new("wt");
            cmd.creation_flags(CREATE_NO_WINDOW);
            if preferred == "wt_tab" {
                // `-w 0` targets the most recently used Windows Terminal
                // window; without it wt always spawns a new one.
                cmd.args(["-w", "0", "new-tab"]);
            }
            if let Some(dir) = cwd {
                cmd.args(["-d", dir]);
            }
            // wt treats `;` as its own sub-command separator, so any semicolon
            // in the PowerShell command (env-var prefixes) must be escaped.
            let escaped = command.replace(';', "\\;");
            let shell = if on_path("pwsh") { "pwsh" } else { "powershell" };
            cmd.args([shell, "-NoExit", "-Command", &escaped]);
        }
        "cmd" => {
            cmd = std::process::Command::new("cmd");
            cmd.creation_flags(CREATE_NEW_CONSOLE);
            // cmd.exe does not follow the MSVCRT quoting rules Command would
            // apply, and the command already contains its own quotes
            // (`set "VAR=value"`), so hand it the tail verbatim.
            // /K keeps the window open after the agent exits.
            cmd.raw_arg("/K").raw_arg(command);
        }
        other => {
            let shell = if other == "pwsh" { "pwsh" } else { "powershell" };
            cmd = std::process::Command::new(shell);
            cmd.creation_flags(CREATE_NEW_CONSOLE);
            cmd.args(["-NoExit", "-Command", command]);
        }
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    // spawn, not status: these shells stay alive for as long as the user keeps
    // the window open.
    cmd.spawn()
        .map_err(|e| format!("Failed to launch terminal ({preferred}): {e}"))?;
    Ok(())
}

// ─── Linux ───────────────────────────────────────────────────────────────────

/// argv for `term` (minus the binary): working directory flag + the command,
/// wrapped so the shell stays open after the agent exits.
#[cfg(target_os = "linux")]
fn linux_args(term: &str, new_tab: bool, cwd: Option<&str>, inner: &str) -> Vec<String> {
    let s = |v: &str| v.to_string();
    let mut a: Vec<String> = Vec::new();
    match term {
        "gnome-terminal" => {
            if new_tab {
                a.push(s("--tab"));
            }
            if let Some(d) = cwd {
                a.push(format!("--working-directory={d}"));
            }
            a.extend([s("--"), s("bash"), s("-lc"), s(inner)]);
        }
        "konsole" => {
            if new_tab {
                a.push(s("--new-tab"));
            }
            if let Some(d) = cwd {
                a.extend([s("--workdir"), s(d)]);
            }
            a.extend([s("-e"), s("bash"), s("-lc"), s(inner)]);
        }
        "xfce4-terminal" => {
            if new_tab {
                a.push(s("--tab"));
            }
            if let Some(d) = cwd {
                a.push(format!("--working-directory={d}"));
            }
            // xfce4-terminal re-parses --command itself, so it needs one
            // already-quoted string rather than a bare argv tail.
            a.push(format!("--command=bash -lc {}", shell_escape_single(inner)));
        }
        "tilix" => {
            a.push(s(if new_tab { "--action=app-new-tab" } else { "--action=app-new-session" }));
            if let Some(d) = cwd {
                a.push(format!("--working-directory={d}"));
            }
            a.extend([s("-e"), format!("bash -lc {}", shell_escape_single(inner))]);
        }
        "kitty" => {
            if let Some(d) = cwd {
                a.extend([s("--directory"), s(d)]);
            }
            a.extend([s("bash"), s("-lc"), s(inner)]);
        }
        "wezterm" => {
            a.push(s("start"));
            if let Some(d) = cwd {
                a.extend([s("--cwd"), s(d)]);
            }
            a.extend([s("--"), s("bash"), s("-lc"), s(inner)]);
        }
        "alacritty" => {
            if let Some(d) = cwd {
                a.extend([s("--working-directory"), s(d)]);
            }
            a.extend([s("-e"), s("bash"), s("-lc"), s(inner)]);
        }
        // xterm and the Debian x-terminal-emulator alternative: no portable
        // cwd flag, so current_dir() below does that job.
        _ => a.extend([s("-e"), s("bash"), s("-lc"), s(inner)]),
    }
    a
}

#[cfg(target_os = "linux")]
fn launch_linux(preferred: &str, command: &str, cwd: Option<&str>) -> Result<(), String> {
    // Keep the shell alive once the agent exits, matching what Terminal.app
    // and `wt`/`-NoExit` do on the other platforms.
    let inner = format!("{command}; exec \"${{SHELL:-bash}}\"");

    let (base, new_tab) = match preferred.strip_suffix("_tab") {
        Some(b) => (b, true),
        None => (preferred, false),
    };
    let candidates: Vec<&str> = if base == "auto" || base.is_empty() {
        LINUX_TERMINALS.iter().map(|(bin, _)| *bin).collect()
    } else {
        vec![base]
    };

    let mut last_err = String::new();
    for term in candidates {
        if !on_path(term) {
            last_err = format!("{term} is not installed");
            continue;
        }
        let mut cmd = std::process::Command::new(term);
        cmd.args(linux_args(term, new_tab, cwd, &inner));
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        match cmd.spawn() {
            Ok(_) => return Ok(()),
            Err(e) => last_err = format!("Failed to launch {term}: {e}"),
        }
    }
    Err(if last_err.is_empty() {
        "No supported terminal emulator found".to_string()
    } else {
        last_err
    })
}

// ─── Local agent-session scan / import ───────────────────────────────────────

// Read-only: walk the known agent directories and report how many sessions
// each holds. Runs off-thread since it touches the filesystem.
#[tauri::command]
pub async fn scan_agent_sources(
    app: tauri::AppHandle,
    overrides: Option<std::collections::HashMap<String, String>>,
) -> Result<Vec<AgentSource>, String> {
    let overrides = overrides.unwrap_or_default();
    tauri::async_runtime::spawn_blocking(move || {
        // Counts for files unchanged since the last import come from the
        // archive; only new or modified transcripts are parsed.
        let state = {
            let db = app.state::<DbState>();
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            agent_scan::load_scan_state(&conn).ok()
        };
        Ok::<_, String>(agent_scan::scan_agent_sources(&overrides, state.as_ref()))
    })
    .await
    .map_err(|e| e.to_string())?
}

// Parse the selected tools' sessions and persist them into the conversation
// store. Mirrors import_zip_file: blocking work off the main thread, progress
// over a dedicated Channel to preserve event ordering. `overrides` carries any
// directories the user picked manually in this dialog session (see
// scan_agent_sources) — not persisted, the frontend re-supplies them.
#[tauri::command]
pub async fn import_agent_sessions(
    app: tauri::AppHandle,
    tools: Vec<String>,
    overrides: Option<std::collections::HashMap<String, String>>,
    on_progress: Channel<ImportProgress>,
) -> Result<ImportSummary, String> {
    let batch_id = Uuid::new_v4().to_string();
    let overrides = overrides.unwrap_or_default();
    on_progress
        .send(ImportProgress { current: 0, total: 0, phase: "parse".to_string() })
        .ok();

    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<DbState>();
        agent_scan::import_agent_sessions(
            &state.0,
            &tools,
            &overrides,
            &batch_id,
            Some(&move |phase: &str, current, total| {
                on_progress
                    .send(ImportProgress { current, total, phase: phase.to_string() })
                    .ok();
            }),
            true,
        )
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod path_grouping_tests {
    use super::*;

    /// The point of list_conversations_by_path is grouping across tools —
    /// a project directory worked on with both Claude Code and Codex should
    /// show every session from either, sorted newest first, and nothing
    /// from an unrelated directory or an empty-summary (non-agent) platform.
    #[test]
    fn groups_claude_code_and_codex_sessions_under_the_same_path_and_excludes_others() {
        let db_path = std::env::temp_dir().join(format!("chatvault_test_path_group_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let conn = crate::db::open(&db_path).unwrap();
        conn.execute_batch(
            "
            INSERT INTO conversations (id, platform, title, cwd, imported_at, updated_at)
                VALUES ('cc:1', 'claude-code', 'CC session', '/Users/dev/reg-factory', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO conversations (id, platform, title, cwd, imported_at, updated_at)
                VALUES ('codex:1', 'codex', 'Codex session', '/Users/dev/reg-factory', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
            INSERT INTO conversations (id, platform, title, cwd, imported_at, updated_at)
                VALUES ('cc:2', 'claude-code', 'Other project', '/Users/dev/other-project', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO conversations (id, platform, title, imported_at)
                VALUES ('claude:1', 'claude', 'ZIP-imported, no cwd', '2026-01-01T00:00:00Z');
            ",
        )
        .unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT id, platform, title, cwd, url, created_at, updated_at, message_count
                 FROM conversations WHERE cwd = ?1 AND cwd != ''
                 ORDER BY COALESCE(updated_at, created_at) DESC",
            )
            .unwrap();
        let ids: Vec<String> = stmt
            .query_map(params!["/Users/dev/reg-factory"], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert_eq!(
            ids,
            vec!["codex:1", "cc:1"],
            "both tools' sessions for the path must come back, newest first, excluding the other project and the non-agent zip import"
        );

        let _ = std::fs::remove_file(&db_path);
    }
}

#[cfg(test)]
mod path_search_tests {
    use super::*;

    /// Same premise as list_conversations_by_path, but exercising the FTS
    /// query: a term appearing in both a Claude Code and a Codex session
    /// under one directory must return both (deduped to one hit each, best
    /// rank kept), while a matching message in a *different* directory must
    /// not leak in.
    #[test]
    fn finds_matches_across_tools_within_one_path_and_excludes_other_paths() {
        let db_path = std::env::temp_dir().join(format!("chatvault_test_path_search_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let conn = crate::db::open(&db_path).unwrap();
        conn.execute_batch(
            "
            INSERT INTO conversations (id, platform, title, cwd, imported_at, updated_at)
                VALUES ('cc:1', 'claude-code', 'CC session', '/Users/dev/proj', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
            INSERT INTO conversations (id, platform, title, cwd, imported_at, updated_at)
                VALUES ('codex:1', 'codex', 'Codex session', '/Users/dev/proj', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z');
            INSERT INTO conversations (id, platform, title, cwd, imported_at, updated_at)
                VALUES ('cc:2', 'claude-code', 'Other project', '/Users/dev/other', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');

            INSERT INTO messages (id, conversation_id, sender, text, seq)
                VALUES ('m1', 'cc:1', 'assistant', 'running the database migration now', 0);
            INSERT INTO messages (id, conversation_id, sender, text, seq)
                VALUES ('m2', 'codex:1', 'assistant', 'database migration finished', 0);
            INSERT INTO messages (id, conversation_id, sender, text, seq)
                VALUES ('m3', 'cc:2', 'assistant', 'database migration for the other project', 0);

            INSERT INTO search_docs (ref_id, conversation_id, kind, text)
                VALUES ('m1', 'cc:1', 'message', 'running the database migration now');
            INSERT INTO search_docs (ref_id, conversation_id, kind, text)
                VALUES ('m2', 'codex:1', 'message', 'database migration finished');
            INSERT INTO search_docs (ref_id, conversation_id, kind, text)
                VALUES ('m3', 'cc:2', 'message', 'database migration for the other project');
            ",
        )
        .unwrap();

        let fts_query = "\"database\"";
        let path = "/Users/dev/proj";
        let mut stmt = conn
            .prepare(
                "SELECT si.ref_id, si.conversation_id, si.kind, snippet(search_index, 3, '【', '】', '…', 12),
                        c.title, c.platform, c.updated_at, c.created_at
                 FROM search_index si
                 JOIN conversations c ON c.id = si.conversation_id
                 WHERE si.text MATCH ?1 AND c.cwd = ?2 AND c.cwd != ''
                 ORDER BY bm25(search_index) ASC LIMIT 400",
            )
            .unwrap();
        let mut rows = stmt.query(params![fts_query, path]).unwrap();
        let mut conv_ids = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            conv_ids.push(row.get::<_, String>(1).unwrap());
        }

        assert_eq!(
            conv_ids.len(),
            2,
            "expected exactly one hit each from cc:1 and codex:1, got {conv_ids:?}"
        );
        assert!(conv_ids.contains(&"cc:1".to_string()));
        assert!(conv_ids.contains(&"codex:1".to_string()));
        assert!(!conv_ids.contains(&"cc:2".to_string()), "hit from a different directory must not appear");

        let _ = std::fs::remove_file(&db_path);
    }
}

#[cfg(test)]
mod delete_tests {
    use super::*;

    /// Seeds one conversation with a message, a favorite on that message, a
    /// search_index row, and an embeddings row — one row in every table that
    /// references a conversation/message, whether via FK cascade or not.
    fn seed(conn: &rusqlite::Connection) {
        conn.execute_batch(
            "
            INSERT INTO conversations (id, platform, title, imported_at, import_batch_id)
                VALUES ('conv-1', 'claude-code', 'Test', '2026-01-01T00:00:00Z', 'batch-1');
            INSERT INTO messages (id, conversation_id, sender, text, seq)
                VALUES ('msg-1', 'conv-1', 'human', 'hello', 0);
            INSERT INTO favorites (id, conversation_id, message_id, selected_text, created_at)
                VALUES ('fav-1', 'conv-1', 'msg-1', 'hello', '2026-01-01T00:00:00Z');
            INSERT INTO search_docs (ref_id, conversation_id, kind, text)
                VALUES ('msg-1', 'conv-1', 'message', 'hello');
            INSERT INTO embeddings (message_id, model, vec) VALUES ('msg-1', 'test-model', x'00');
            ",
        )
        .unwrap();
    }

    fn counts(conn: &rusqlite::Connection) -> (i64, i64, i64, i64, i64) {
        let c = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        (
            c("SELECT COUNT(*) FROM conversations"),
            c("SELECT COUNT(*) FROM messages"),
            c("SELECT COUNT(*) FROM favorites"),
            c("SELECT COUNT(*) FROM search_index"),
            c("SELECT COUNT(*) FROM embeddings"),
        )
    }

    /// The risk this guards against: messages/favorites cascade via FK, but
    /// search_index (FTS5, no FK support) and embeddings (no FK defined) do
    /// not — a naive "just DELETE FROM conversations" would leave orphaned
    /// rows in both, silently bloating the FTS index and leaking stale
    /// embeddings for a message_id that no longer exists.
    #[test]
    fn delete_conversation_dependents_cleans_up_everything() {
        let db_path = std::env::temp_dir().join(format!("chatvault_test_delete_conv_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let mut conn = crate::db::open(&db_path).unwrap();
        seed(&conn);
        assert_eq!(counts(&conn), (1, 1, 1, 1, 1), "seed should populate every table once");

        let tx = conn.transaction().unwrap();
        delete_conversation_dependents(&tx, "conv-1").unwrap();
        tx.execute("DELETE FROM conversations WHERE id = 'conv-1'", []).unwrap();
        tx.commit().unwrap();

        assert_eq!(
            counts(&conn),
            (0, 0, 0, 0, 0),
            "conversation delete must clear messages/favorites (FK cascade) and search_index/embeddings (explicit)"
        );

        let _ = std::fs::remove_file(&db_path);
    }

    /// The batch delete is set-based (one statement for the whole batch) rather
    /// than a loop over `delete_conversation_dependents`, so it needs its own
    /// guard: it must clear exactly the same tables, and only for the batch
    /// being deleted.
    #[test]
    fn delete_batch_dependents_clears_the_batch_and_leaves_other_batches_alone() {
        let db_path = std::env::temp_dir().join(format!("chatvault_test_delete_batch_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let mut conn = crate::db::open(&db_path).unwrap();
        seed(&conn);
        conn.execute_batch(
            "
            INSERT INTO conversations (id, platform, title, imported_at, import_batch_id)
                VALUES ('conv-9', 'claude', 'Other batch', '2026-01-01T00:00:00Z', 'batch-2');
            INSERT INTO messages (id, conversation_id, sender, text, seq)
                VALUES ('msg-9', 'conv-9', 'human', 'keep me', 0);
            INSERT INTO search_docs (ref_id, conversation_id, kind, text)
                VALUES ('msg-9', 'conv-9', 'message', 'keep me');
            INSERT INTO embeddings (message_id, model, vec) VALUES ('msg-9', 'test-model', x'01');
            ",
        )
        .unwrap();

        let tx = conn.transaction().unwrap();
        delete_batch_dependents(&tx, "batch-1").unwrap();
        tx.execute("DELETE FROM conversations WHERE import_batch_id = 'batch-1'", []).unwrap();
        tx.commit().unwrap();

        assert_eq!(
            counts(&conn),
            (1, 1, 0, 1, 1),
            "only batch-2's conversation/message/search row/embedding may survive"
        );
        let surviving: String = conn
            .query_row("SELECT id FROM conversations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(surviving, "conv-9");

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn delete_conversation_dependents_only_affects_the_target_conversation() {
        let db_path = std::env::temp_dir().join(format!("chatvault_test_delete_conv_scoped_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let mut conn = crate::db::open(&db_path).unwrap();
        seed(&conn);
        conn.execute_batch(
            "
            INSERT INTO conversations (id, platform, title, imported_at, import_batch_id)
                VALUES ('conv-2', 'claude-code', 'Other', '2026-01-01T00:00:00Z', 'batch-1');
            INSERT INTO messages (id, conversation_id, sender, text, seq)
                VALUES ('msg-2', 'conv-2', 'human', 'untouched', 0);
            INSERT INTO search_docs (ref_id, conversation_id, kind, text)
                VALUES ('msg-2', 'conv-2', 'message', 'untouched');
            ",
        )
        .unwrap();

        let tx = conn.transaction().unwrap();
        delete_conversation_dependents(&tx, "conv-1").unwrap();
        tx.execute("DELETE FROM conversations WHERE id = 'conv-1'", []).unwrap();
        tx.commit().unwrap();

        let remaining_conv: i64 = conn.query_row("SELECT COUNT(*) FROM conversations WHERE id = 'conv-2'", [], |r| r.get(0)).unwrap();
        let remaining_msg: i64 = conn.query_row("SELECT COUNT(*) FROM messages WHERE conversation_id = 'conv-2'", [], |r| r.get(0)).unwrap();
        let remaining_fts: i64 = conn.query_row("SELECT COUNT(*) FROM search_index WHERE conversation_id = 'conv-2'", [], |r| r.get(0)).unwrap();
        assert_eq!((remaining_conv, remaining_msg, remaining_fts), (1, 1, 1), "unrelated conversation must survive untouched");

        let _ = std::fs::remove_file(&db_path);
    }
}

#[cfg(test)]
mod model_filter_tests {
    use super::*;

    /// Models are stored comma-joined on the conversation row, so the filter
    /// has to match a whole element: picking "gpt-5" must not also return the
    /// sessions that ran on "gpt-5-codex", and a conversation that used a
    /// model at any point must match even when it also used others.
    #[test]
    fn model_filter_matches_whole_entries_only() {
        let db_path = std::env::temp_dir().join(format!("chatvault_test_model_filter_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let conn = crate::db::open(&db_path).unwrap();
        conn.execute_batch(
            "
            INSERT INTO conversations (id, platform, title, models, imported_at)
                VALUES ('a', 'claude-code', 'Opus only', 'claude-opus-5', '2026-01-01T00:00:00Z');
            INSERT INTO conversations (id, platform, title, models, imported_at)
                VALUES ('b', 'claude-code', 'Switched mid-session', 'claude-sonnet-4-6,claude-opus-5', '2026-01-01T00:00:00Z');
            INSERT INTO conversations (id, platform, title, models, imported_at)
                VALUES ('c', 'codex', 'Codex', 'gpt-5-codex', '2026-01-01T00:00:00Z');
            INSERT INTO conversations (id, platform, title, models, imported_at)
                VALUES ('d', 'codex', 'Plain GPT-5', 'gpt-5', '2026-01-01T00:00:00Z');
            INSERT INTO conversations (id, platform, title, imported_at)
                VALUES ('e', 'claude', 'ZIP import, no model recorded', '2026-01-01T00:00:00Z');
            ",
        )
        .unwrap();

        let matching = |model: &str| -> Vec<String> {
            let sql = format!(
                "SELECT id FROM conversations WHERE {} ORDER BY id",
                model_clause("models", 1)
            );
            let mut stmt = conn.prepare(&sql).unwrap();
            stmt.query_map(params![model], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };

        assert_eq!(matching("claude-opus-5"), vec!["a", "b"], "matches any position in the list");
        assert_eq!(matching("gpt-5"), vec!["d"], "must not match the 'gpt-5-codex' prefix");
        assert_eq!(matching("gpt-5-codex"), vec!["c"]);
        assert_eq!(
            matching(""),
            vec!["a", "b", "c", "d", "e"],
            "an empty filter is 'all models', including conversations with none recorded"
        );

        let _ = std::fs::remove_file(&db_path);
    }
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    #[test]
    fn resume_command_per_shell_with_proxy_args_and_fork() {
        let r = build_resume_command("claude-code", "cc:abc", "", "/w/my proj", "http://p:1", "--verbose", "posix", true).unwrap();
        assert_eq!(r.cmd, "HTTPS_PROXY=http://p:1 HTTP_PROXY=http://p:1 ALL_PROXY=http://p:1 claude --resume abc --fork-session --verbose");
        assert_eq!(r.cwd.as_deref(), Some("/w/my proj"));
        assert_eq!(r.full, format!("cd '/w/my proj' && {}", r.cmd));

        let r = build_resume_command("gemini", "gemini:s1", "", "C:\\w", "", "", "powershell", true).unwrap();
        assert_eq!((r.cmd.as_str(), r.full.as_str()), ("gemini --resume s1", "cd 'C:\\w'; gemini --resume s1"));

        let r = build_resume_command("opencode", "opencode:ses_1", "", "", "http://p", "", "cmd", false).unwrap();
        assert!(r.cmd.starts_with("set \"HTTPS_PROXY=http://p\" && "));
        assert!(r.cmd.ends_with("opencode -s ses_1"));
        assert_eq!((r.cwd, r.full.clone()), (None, r.cmd.clone()));

        assert_eq!(build_resume_command("pi", "pi:x", "", "/w", "", "", "posix", false), None);
        assert_eq!(build_resume_command("claude", "x", "", "", "", "", "posix", false), None);
    }

    #[test]
    fn mac_terminal_invocations() {
        let cmd = "claude --resume abc-123";
        assert_eq!(
            ghostty_args(cmd, Some("/tmp/p dir")),
            vec!["-na", "Ghostty", "--args", "--quit-after-last-window-closed=true", "--working-directory=/tmp/p dir", "--input=raw:claude --resume abc-123\\n"]
        );
        assert_eq!(ghostty_args("a\\b\nc", None).last().unwrap(), "--input=raw:a\\\\b\\nc\\n");
        let inner = ["/bin/zsh", "-l", "-c", "claude --resume abc-123; exec /bin/zsh -l"];
        let with = |head: &[&str], tail: &[&str]| -> Vec<String> { head.iter().chain(tail).map(|s| s.to_string()).collect() };
        assert_eq!(wezterm_args(cmd, Some("/tmp/p"), "/bin/zsh"), with(&["-na", "WezTerm", "--args", "start", "--cwd", "/tmp/p", "--"], &inner));
        assert_eq!(wezterm_args(cmd, None, "/bin/zsh"), with(&["-na", "WezTerm", "--args", "start", "--"], &inner));
        assert_eq!(kitty_args(cmd, Some("/tmp/p"), "/bin/zsh"), with(&["-na", "kitty", "--args", "--directory", "/tmp/p"], &inner));
        assert_eq!(alacritty_args(cmd, Some("/tmp/p"), "/bin/zsh"), with(&["-na", "Alacritty", "--args", "--working-directory", "/tmp/p", "-e"], &inner));
        assert_eq!(warp_script("HTTPS_PROXY=x claude --resume a"), "#!/bin/sh\nrm -- \"$0\"\nexec env HTTPS_PROXY=x claude --resume a\n");
        assert_eq!(warp_url("/tmp/my dir/.s.sh"), "warp://action/new_tab?path=/tmp/my%20dir/.s.sh");
    }
}
