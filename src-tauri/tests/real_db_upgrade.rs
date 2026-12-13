//! Upgrade dry-run against a copy of the real archive:
//! `CF_DB_COPY=/tmp/cf/copy.db cargo test --release --test real_db_upgrade -- --ignored --nocapture`

use app_lib::test_support::*;
use std::time::Instant;

#[test]
#[ignore]
fn upgrade_a_copy_of_the_real_archive() {
    let Ok(path) = std::env::var("CF_DB_COPY") else { return };
    let path = std::path::PathBuf::from(path);

    let t = Instant::now();
    let conn = open_for_test(&path).unwrap();
    println!("open+migrate: {:?}, queued for index: {}", t.elapsed(), search_pending(&conn));
    let db = std::sync::Mutex::new(conn);

    let t = Instant::now();
    let mut steps = 0;
    let mut worst = std::time::Duration::ZERO;
    loop {
        let s = Instant::now();
        let left = backfill_step(&mut db.lock().unwrap(), 20).unwrap();
        worst = worst.max(s.elapsed());
        steps += 1;
        if left == 0 {
            backfill_step(&mut db.lock().unwrap(), 20).unwrap();
            break;
        }
    }
    println!("backfill: {:?} in {steps} steps, longest lock {:?}", t.elapsed(), worst);

    for (label, manual) in [("first sync (re-reads all)", false), ("second sync (incremental)", false)] {
        let t = Instant::now();
        let s = scan_agents_for_test(&db, &[], &Default::default(), &uuid::Uuid::new_v4().to_string(), None, manual).unwrap();
        println!("{label}: {:?} added {} updated {} skipped {}", t.elapsed(), s.added, s.updated, s.skipped);
    }

    let conn = db.lock().unwrap();
    for q in ["数据库", "方案", "cargo build", "trigram"] {
        let tq = text_query(q).unwrap();
        let sql = format!(
            "SELECT COUNT(DISTINCT si.conversation_id) FROM search_index si JOIN conversations c ON c.id = si.conversation_id WHERE {}",
            tq.where_sql(1)
        );
        let t = Instant::now();
        let n: i64 = conn.query_row(&sql, [tq.param()], |r| r.get(0)).unwrap();
        println!("search {q:?}: {n} conversations in {:?}", t.elapsed());
    }
    let agent_left: i64 = conn
        .query_row("SELECT COUNT(*) FROM conversations WHERE id LIKE 'cc:agent-%'", [], |r| r.get(0))
        .unwrap();
    let with_meta: i64 = conn
        .query_row("SELECT COUNT(*) FROM messages WHERE meta IS NOT NULL", [], |r| r.get(0))
        .unwrap();
    let tokens: i64 = conn
        .query_row("SELECT SUM(tokens_in + tokens_out + tokens_cache_read) FROM conversations", [], |r| r.get(0))
        .unwrap();
    println!("subagent sessions left: {agent_left}, messages with meta: {with_meta}, tokens recorded: {tokens}");
    println!("db size: {} MB", std::fs::metadata(&path).unwrap().len() / 1_000_000);
}
