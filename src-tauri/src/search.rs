//! Full-text index shared by the app's search box and the MCP server.
//!
//! `search_index` is an FTS5 table using the `trigram` tokenizer. The default
//! `unicode61` tokenizer only splits on spaces and punctuation, so a run of
//! Chinese became one huge token and "方案" could never find "重构方案".
//! Trigram indexes every three-character window instead, which makes any
//! substring of three or more characters searchable in any script. Shorter
//! queries can't use the index and fall back to a LIKE scan of the same table.

use rusqlite::{params, Connection};
use std::borrow::Cow;

/// The indexed text lives in `search_docs`, an ordinary table with a B-tree
/// on `conversation_id`; `search_index` is an FTS5 index over it kept in step
/// by triggers. Writers only ever touch `search_docs`.
///
/// An FTS5 table can't index a column for equality, so with the text stored
/// in the FTS table itself, "delete this conversation's rows" scanned the
/// whole index — seconds per re-imported conversation on a large archive,
/// under the database lock. Through `search_docs` it is an index lookup, and
/// removing a row from the FTS index costs only that row's own trigrams.
pub const CREATE_INDEX_SQL: &str = "
CREATE TABLE IF NOT EXISTS search_docs (
    id INTEGER PRIMARY KEY,
    ref_id TEXT NOT NULL,
    conversation_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    text TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_search_docs_conv ON search_docs(conversation_id);
CREATE VIRTUAL TABLE IF NOT EXISTS search_index USING fts5(
    ref_id UNINDEXED,
    conversation_id UNINDEXED,
    kind UNINDEXED,
    text,
    content='search_docs',
    content_rowid='id',
    tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS search_docs_ai AFTER INSERT ON search_docs BEGIN
    INSERT INTO search_index (rowid, ref_id, conversation_id, kind, text)
    VALUES (new.id, new.ref_id, new.conversation_id, new.kind, new.text);
END;
CREATE TRIGGER IF NOT EXISTS search_docs_ad AFTER DELETE ON search_docs BEGIN
    INSERT INTO search_index (search_index, rowid, ref_id, conversation_id, kind, text)
    VALUES ('delete', old.id, old.ref_id, old.conversation_id, old.kind, old.text);
END;
CREATE TRIGGER IF NOT EXISTS search_docs_au AFTER UPDATE ON search_docs BEGIN
    INSERT INTO search_index (search_index, rowid, ref_id, conversation_id, kind, text)
    VALUES ('delete', old.id, old.ref_id, old.conversation_id, old.kind, old.text);
    INSERT INTO search_index (rowid, ref_id, conversation_id, kind, text)
    VALUES (new.id, new.ref_id, new.conversation_id, new.kind, new.text);
END;
";

/// Statement every writer uses to add a row to the index.
pub const INSERT_DOC_SQL: &str =
    "INSERT INTO search_docs (ref_id, conversation_id, kind, text) VALUES (?1, ?2, ?3, ?4)";

/// Longest stretch of a tool call / tool result that is indexed. These are
/// file bodies and command output — searchable enough from their first few
/// KB, and a trigram index on all of it would roughly double the database.
const TOOL_TEXT_CAP: usize = 4_096;

/// What goes into the index for one message.
pub fn fts_text<'a>(message_kind: &str, text: &'a str) -> Cow<'a, str> {
    let stripped = strip_data_uris(text);
    if matches!(message_kind, "tool_use" | "tool_result") && stripped.len() > TOOL_TEXT_CAP {
        let mut end = TOOL_TEXT_CAP;
        while !stripped.is_char_boundary(end) {
            end -= 1;
        }
        return Cow::Owned(stripped[..end].to_string());
    }
    stripped
}

/// Replace markdown images whose src is a data URI with a short marker so
/// base64 payloads stay out of the index. Agent sessions write the src in
/// angle brackets (`![](<data:…>)`), exports without (`![](data:…)`).
pub fn strip_data_uris(text: &str) -> Cow<'_, str> {
    if !text.contains("](data:") && !text.contains("](<data:") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len().min(4096));
    let mut rest = text;
    while let Some(img_start) = rest.find("![") {
        out.push_str(&rest[..img_start]);
        let tail = &rest[img_start + 2..];
        let found = ["](<data:", "](data:"]
            .iter()
            .filter_map(|m| tail.find(m).map(|i| (i, *m)))
            .min_by_key(|(i, _)| *i);
        if let Some((bracket, marker)) = found {
            // Only when the `](` closes this image's alt text.
            if !tail[..bracket].contains('\n') {
                let after = &tail[bracket + marker.len()..];
                let close = if marker.starts_with("](<") { after.find(">)").map(|i| i + 2) } else { after.find(')').map(|i| i + 1) };
                if let Some(close) = close {
                    out.push_str("[图片]");
                    rest = &after[close..];
                    continue;
                }
            }
        }
        out.push_str("![");
        rest = tail;
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// A search box query, compiled for the trigram index.
pub enum TextQuery {
    /// Every term is at least three characters: an indexed phrase match.
    Match(String),
    /// Some term is shorter than a trigram: substring scan. `needle` is what
    /// the snippet highlights.
    Like { pattern: String, needle: String },
}

impl TextQuery {
    /// `None` for a blank query. Each whitespace-separated term must appear
    /// (in any order) for `Match`; `Like` matches the query as typed.
    pub fn parse(q: &str) -> Option<Self> {
        let terms: Vec<&str> = q.split_whitespace().collect();
        if terms.is_empty() {
            return None;
        }
        if terms.iter().all(|t| t.chars().count() >= 3) {
            let phrase = terms
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" ");
            Some(TextQuery::Match(phrase))
        } else {
            let needle = terms.join(" ");
            Some(TextQuery::Like { pattern: format!("%{}%", escape_like(&needle)), needle })
        }
    }

    pub fn is_match(&self) -> bool {
        matches!(self, TextQuery::Match(_))
    }

    /// Table to select from as `si`: the FTS index for a MATCH, the plain
    /// text table for a substring scan (scanning it directly is several
    /// times faster than scanning through the FTS table's content lookups).
    pub fn table(&self) -> &'static str {
        match self {
            TextQuery::Match(_) => "search_index",
            TextQuery::Like { .. } => "search_docs",
        }
    }

    /// `WHERE` fragment against `{table} si`, bound to parameter `?n`.
    pub fn where_sql(&self, n: usize) -> String {
        match self {
            TextQuery::Match(_) => format!("si.text MATCH ?{n}"),
            TextQuery::Like { .. } => format!("si.text LIKE ?{n} ESCAPE '\\'"),
        }
    }

    pub fn param(&self) -> String {
        match self {
            TextQuery::Match(q) => q.clone(),
            TextQuery::Like { pattern, .. } => pattern.clone(),
        }
    }

    /// bm25 is only defined for a MATCH; a substring scan lists newest first.
    pub fn order_sql(&self) -> &'static str {
        match self {
            TextQuery::Match(_) => "bm25(search_index) ASC",
            TextQuery::Like { .. } => "COALESCE(c.updated_at, c.created_at) DESC",
        }
    }

    /// Column expression producing the snippet source; pass the value to
    /// [`TextQuery::snippet`].
    pub fn snippet_sql(&self, tokens: u32) -> String {
        match self {
            TextQuery::Match(_) => format!("snippet(search_index, 3, '【', '】', '…', {tokens})"),
            TextQuery::Like { .. } => "si.text".to_string(),
        }
    }

    pub fn snippet(&self, raw: String) -> String {
        match self {
            TextQuery::Match(_) => raw,
            TextQuery::Like { needle, .. } => make_snippet(&raw, needle, 40),
        }
    }
}

/// Builds a `…before【match】after…` window around the first occurrence, mirroring
/// what FTS5's `snippet()` produces so both search modes read the same.
pub fn make_snippet(text: &str, needle: &str, radius: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let lower_text = text.to_lowercase();
    let lower_needle = needle.to_lowercase();
    let pos = lower_text
        .find(&lower_needle)
        .map(|b| lower_text[..b].chars().count())
        .unwrap_or(0)
        .min(chars.len());
    let n_len = needle.chars().count().min(chars.len() - pos);
    let start = pos.saturating_sub(radius);
    let end = (pos + n_len + radius).min(chars.len());
    let take = |r: std::ops::Range<usize>| -> String { chars[r].iter().collect() };
    format!(
        "{}{}【{}】{}{}",
        if start > 0 { "…" } else { "" },
        take(start..pos),
        take(pos..pos + n_len),
        take(pos + n_len..end),
        if end < chars.len() { "…" } else { "" },
    )
}

pub fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

// ─── Migration from the old unicode61 index ─────────────────────────────────

/// Called from `db::open`. A database whose index predates the current
/// layout (the original unicode61 table, or the first trigram table that held
/// its own text) keeps it aside as `search_index_legacy` and gets the new,
/// empty one with every conversation queued in `fts_backfill`;
/// [`backfill_step`] fills it in the background in small batches, so opening
/// the app doesn't wait the minute a large archive takes. The legacy table is
/// dropped once that's done.
pub fn ensure_index(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch("CREATE TABLE IF NOT EXISTS fts_backfill (conversation_id TEXT PRIMARY KEY);")?;
    let sql: Option<String> = conn
        .query_row("SELECT sql FROM sqlite_master WHERE name = 'search_index'", [], |r| r.get(0))
        .ok();
    if sql.as_deref().is_some_and(|s| s.contains("content='search_docs'")) {
        return Ok(());
    }
    let legacy_exists: bool = conn
        .query_row("SELECT 1 FROM sqlite_master WHERE name = 'search_index_legacy'", [], |_| Ok(()))
        .is_ok();
    let mut batch = String::from("BEGIN;\n");
    if sql.is_some() {
        // An interrupted earlier migration leaves a legacy table behind; the
        // current one is the newer of the two.
        if legacy_exists {
            batch.push_str("DROP TABLE search_index_legacy;\n");
        }
        batch.push_str("ALTER TABLE search_index RENAME TO search_index_legacy;\n");
    }
    batch.push_str(&format!(
        "DROP TABLE IF EXISTS search_docs;
         {CREATE_INDEX_SQL}
         INSERT OR IGNORE INTO fts_backfill (conversation_id) SELECT id FROM conversations;
         COMMIT;"
    ));
    conn.execute_batch(&batch)
}

/// Remove every indexed row of the conversations listed in `where_sql`
/// (a condition on `conversation_id`).
pub fn delete_docs(conn: &Connection, where_sql: &str, params: impl rusqlite::Params) -> rusqlite::Result<usize> {
    conn.execute(&format!("DELETE FROM search_docs WHERE {where_sql}"), params)
}

/// Writers call this after indexing a conversation themselves, so the
/// backfill doesn't index it a second time.
pub fn mark_indexed(conn: &Connection, conversation_id: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM fts_backfill WHERE conversation_id = ?1", params![conversation_id])?;
    Ok(())
}

/// Messages indexed per backfill step: each step holds the database lock,
/// so it's bounded by work rather than by conversation count — one
/// conversation can have ten thousand messages.
const BACKFILL_MESSAGE_BUDGET: i64 = 800;

/// Index up to `batch` queued conversations, stopping early once about
/// `BACKFILL_MESSAGE_BUDGET` messages are done. Returns how many are still
/// queued.
pub fn backfill_step(conn: &mut Connection, batch: i64) -> rusqlite::Result<i64> {
    let tx = conn.transaction()?;
    let ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT b.conversation_id, (SELECT COUNT(*) FROM messages m WHERE m.conversation_id = b.conversation_id)
             FROM fts_backfill b LIMIT ?1",
        )?;
        let rows = stmt.query_map([batch], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = Vec::new();
        let mut budget = 0;
        for row in rows {
            let (id, n) = row?;
            if !out.is_empty() && budget + n > BACKFILL_MESSAGE_BUDGET {
                break;
            }
            budget += n;
            out.push(id);
        }
        out
    };
    // The old index goes first, not last: its pages then go back on the
    // free list and the new index reuses them, instead of the file growing by
    // the size of both.
    tx.execute_batch("DROP TABLE IF EXISTS search_index_legacy;")?;
    if ids.is_empty() {
        tx.commit()?;
        return Ok(0);
    }
    {
        let mut ins = tx.prepare(INSERT_DOC_SQL)?;
        let mut conv = tx.prepare("SELECT title, summary FROM conversations WHERE id = ?1")?;
        let mut msgs = tx.prepare("SELECT id, kind, text FROM messages WHERE conversation_id = ?1")?;
        let mut done = tx.prepare("DELETE FROM fts_backfill WHERE conversation_id = ?1")?;
        for id in &ids {
            if let Ok((title, summary)) =
                conv.query_row([id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                ins.execute(params![id, id, "title", format!("{title} {summary}")])?;
                let mut rows = msgs.query([id])?;
                while let Some(r) = rows.next()? {
                    let mid: String = r.get(0)?;
                    let kind: String = r.get(1)?;
                    let text: String = r.get(2)?;
                    ins.execute(params![mid, id, "message", fts_text(&kind, &text).as_ref()])?;
                }
            }
            done.execute([id])?;
        }
    }
    let remaining: i64 = tx.query_row("SELECT COUNT(*) FROM fts_backfill", [], |r| r.get(0))?;
    tx.commit()?;
    Ok(remaining)
}

pub fn pending(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM fts_backfill", [], |r| r.get(0)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_terms_fall_back_to_substring_and_long_ones_are_quoted_phrases() {
        assert!(matches!(TextQuery::parse("重构方案"), Some(TextQuery::Match(q)) if q == "\"重构方案\""));
        assert!(matches!(TextQuery::parse("db migration"), Some(TextQuery::Like { needle, .. }) if needle == "db migration"));
        assert!(matches!(TextQuery::parse("cc:abc \"x\"y"), Some(TextQuery::Match(q)) if q == "\"cc:abc\" \"\"\"x\"\"y\""));
        assert!(TextQuery::parse("   ").is_none());
    }

    #[test]
    fn data_uris_in_both_forms_are_stripped() {
        assert_eq!(strip_data_uris("a ![](<data:image/png;base64,AAAA>) b"), "a [图片] b");
        assert_eq!(strip_data_uris("a ![x](data:image/png;base64,AAAA) b"), "a [图片] b");
        assert_eq!(strip_data_uris("no images"), "no images");
    }

    #[test]
    fn legacy_index_is_rebuilt_as_trigram_by_backfill() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE conversations (id TEXT PRIMARY KEY, title TEXT, summary TEXT);
             CREATE TABLE messages (id TEXT PRIMARY KEY, conversation_id TEXT, kind TEXT, text TEXT);
             CREATE VIRTUAL TABLE search_index USING fts5(ref_id UNINDEXED, conversation_id UNINDEXED, kind UNINDEXED, text);
             INSERT INTO conversations VALUES ('c1', '数据库迁移', '');
             INSERT INTO messages VALUES ('m1', 'c1', 'text', '我们先做重构方案再说');",
        )
        .unwrap();
        ensure_index(&conn).unwrap();
        assert_eq!(pending(&conn), 1);
        assert_eq!(backfill_step(&mut conn, 10).unwrap(), 0);
        assert_eq!(backfill_step(&mut conn, 10).unwrap(), 0, "second step drops the legacy table");
        let hits: i64 = conn
            .query_row("SELECT COUNT(*) FROM search_index WHERE text MATCH '\"方案\"'", [], |r| r.get(0))
            .unwrap_or(-1);
        // Two characters is below a trigram: MATCH finds nothing, LIKE does.
        assert_eq!(hits, 0);
        let like: i64 = conn
            .query_row("SELECT COUNT(*) FROM search_index WHERE text LIKE '%方案%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(like, 1);
        let tri: i64 = conn
            .query_row("SELECT COUNT(*) FROM search_index WHERE text MATCH '\"重构方案\"'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tri, 1);
        let legacy: i64 = conn
            .query_row("SELECT COUNT(*) FROM sqlite_master WHERE name = 'search_index_legacy'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(legacy, 0);
    }
}
