use vynkor::events::store::EventStore;
use vynkor::proto::vynkor::Event;

fn tmp_store(tag: &str) -> EventStore {
    // S2: use a private 0o700 dir — the ownership check rejects world-writable /tmp
    let dir = std::env::temp_dir().join(format!("vynkor_store_test_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // set 0o700 so the ownership check passes
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    EventStore::new(&dir).expect("EventStore::new must succeed")
}

fn ev(id: &str) -> Event {
    Event {
        event_id: id.to_string(),
        event_type: "t".to_string(),
        payload_json: b"{}".to_vec(),
        retry_count: 0,
        ..Default::default()
    }
}

// ── Unit tests: persist / mark_delivered / pending_older_than ────────────────

#[test]
fn persist_creates_pending_entry() {
    let store = tmp_store("persist_creates");
    store.persist(&ev("x"));
    let ids: Vec<String> = store
        .pending_older_than(0)
        .into_iter()
        .map(|e| e.event_id)
        .collect();
    assert_eq!(ids, vec!["x".to_string()]);
}

#[test]
fn persist_is_idempotent() {
    let store = tmp_store("persist_idempotent");
    store.persist(&ev("dup"));
    store.persist(&ev("dup")); // second call must be a no-op
    let rows = store.pending_older_than(0);
    assert_eq!(
        rows.len(),
        1,
        "duplicate persist must not create a second row"
    );
}

#[test]
fn mark_delivered_removes_from_pending() {
    let store = tmp_store("mark_delivered");
    store.persist(&ev("y"));
    store.mark_delivered("y");
    let rows = store.pending_older_than(0);
    assert!(
        rows.is_empty(),
        "delivered event must not appear in pending"
    );
}

#[test]
fn pending_older_than_ignores_fresh_events() {
    let store = tmp_store("fresh");
    store.persist(&ev("fresh"));
    // age threshold of 1 hour — just-created event must not appear
    let rows = store.pending_older_than(3600);
    assert!(
        rows.is_empty(),
        "fresh event must not appear before age threshold"
    );
}

// ── Unit tests: retry / dead ─────────────────────────────────────────────────

#[test]
fn increment_retry_increments_count_below_max() {
    let store = tmp_store("retry_count");
    store.persist(&ev("r"));
    store.increment_retry_or_dead("r", 5); // max=5, count becomes 1 → still pending
    let rows = store.pending_older_than(0);
    assert_eq!(rows.len(), 1, "event below max_retries must remain pending");
    assert_eq!(
        rows[0].retry_count, 1,
        "retry_count must be 1 after one increment"
    );
}

#[test]
fn increment_retry_marks_dead_at_max() {
    let store = tmp_store("retry_dead");
    store.persist(&ev("d"));
    store.increment_retry_or_dead("d", 1); // max=1, count becomes 1 → dead
    let rows = store.pending_older_than(0);
    assert!(
        rows.is_empty(),
        "event at max_retries must become dead (not pending)"
    );
}

#[test]
fn prune_removes_terminal_events_keeps_pending() {
    let store = tmp_store("prune");

    // delivered
    store.persist(&ev("a"));
    store.mark_delivered("a");
    // dead: one retry with max_retries=1 marks it dead
    store.persist(&ev("c"));
    store.increment_retry_or_dead("c", 1);
    // pending
    store.persist(&ev("b"));

    // retention 0: every terminal event up to now is eligible
    let removed = store.prune(0);
    assert_eq!(removed, 2, "delivered + dead must be pruned");

    // pending event survives
    let ids: Vec<String> = store
        .pending_older_than(0)
        .into_iter()
        .map(|e| e.event_id)
        .collect();
    assert_eq!(ids, vec!["b".to_string()], "only pending must remain");
}

#[test]
fn prune_respects_retention_window() {
    let store = tmp_store("retain");
    store.persist(&ev("a"));
    store.mark_delivered("a");

    // generous retention: the just-created terminal event is too new to prune
    let removed = store.prune(3600);
    assert_eq!(removed, 0, "recent terminal event must be retained");
}

#[cfg(unix)]
#[test]
fn new_rejects_world_writable_dir() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!(
        "vynkor_store_test_world_writable_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();

    match EventStore::new(&dir) {
        Err(e) => {
            let err = e.to_string();
            assert!(
                err.contains("world-writable"),
                "error must mention world-writable: {err}"
            );
        }
        Ok(_) => panic!("EventStore::new must reject world-writable dir (AUDIT S2)"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// PERF-2: the async entry points round-trip through spawn_blocking and keep
// the same store semantics (idempotent persist, delivered leaves pending)
#[tokio::test]
async fn async_persist_and_mark_delivered_round_trip() {
    let store = std::sync::Arc::new(tmp_store("async_roundtrip"));
    store.persist_async(ev("a1")).await;
    store.persist_async(ev("a1")).await;
    assert_eq!(store.pending_older_than(0).len(), 1);
    store.mark_delivered_async("a1".to_string()).await;
    assert!(store.pending_older_than(0).is_empty());
}

// ── FND-10: seq, epoch, meta, schema migration ───────────────────────────────

fn tmp_dir(tag: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("vynkor_store_fnd10_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

#[test]
fn events_after_returns_store_order_with_increasing_seq() {
    let store = tmp_store("events_after");
    for id in ["a", "b", "c"] {
        store.persist(&ev(id));
    }
    let all = store.events_after(0, 10);
    let ids: Vec<&str> = all.iter().map(|(_, e)| e.event_id.as_str()).collect();
    assert_eq!(ids, ["a", "b", "c"]);
    assert!(all.windows(2).all(|w| w[0].0 < w[1].0));
    assert_eq!(store.head_seq(), all[2].0);
    let tail = store.events_after(all[0].0, 10);
    assert_eq!(tail.len(), 2);
    assert_eq!(store.events_after(0, 2).len(), 2, "limit honoured");
}

#[test]
fn persist_new_reports_duplicates() {
    let store = tmp_store("persist_new");
    assert_eq!(store.persist_new(&ev("dup")), Some(true));
    assert_eq!(store.persist_new(&ev("dup")), Some(false));
    assert_eq!(store.events_after(0, 10).len(), 1);
}

#[test]
fn seq_never_goes_back_after_prune_empties_the_table() {
    let store = tmp_store("seq_prune");
    store.persist(&ev("old"));
    let first = store.head_seq();
    store.mark_delivered("old");
    // retention 0: every terminal row is due
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(store.prune(0), 1);
    assert_eq!(store.oldest_seq(), None);
    store.persist(&ev("new"));
    let (seq, _) = store.events_after(0, 10).pop().unwrap();
    assert!(seq > first, "AUTOINCREMENT must not reuse seq {first}");
}

#[test]
fn epoch_and_meta_survive_reopen() {
    let dir = tmp_dir("epoch");
    let (epoch, head) = {
        let s = EventStore::new(&dir).unwrap();
        s.persist(&ev("x"));
        s.set_meta("bridge_cursor", "abc:1");
        s.set_meta("bridge_cursor", "abc:2");
        (s.epoch().to_string(), s.head_seq())
    };
    assert_eq!(epoch.len(), 16);
    let s = EventStore::new(&dir).unwrap();
    assert_eq!(s.epoch(), epoch);
    assert_eq!(s.head_seq(), head);
    assert_eq!(s.get_meta("bridge_cursor").as_deref(), Some("abc:2"));
    assert_eq!(s.get_meta("missing"), None);
    // a fresh store is a different epoch
    assert_ne!(tmp_store("epoch_other").epoch(), epoch);
}

#[test]
fn legacy_events_db_is_migrated_in_insertion_order() {
    let dir = tmp_dir("legacy");
    {
        let c = rusqlite::Connection::open(dir.join("events.db")).unwrap();
        c.execute_batch(
            "CREATE TABLE events (
                event_id TEXT PRIMARY KEY, event_type TEXT NOT NULL,
                payload_json BLOB NOT NULL, status TEXT NOT NULL DEFAULT 'pending',
                created_at INTEGER NOT NULL, retry_count INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX events_status_created ON events(status, created_at);
             INSERT INTO events VALUES ('z-first', 't', x'7b7d', 'pending', 5, 2);
             INSERT INTO events VALUES ('a-second', 't', x'7b7d', 'delivered', 1, 0);",
        )
        .unwrap();
    }
    let s = EventStore::new(&dir).unwrap();
    let rows = s.events_after(0, 10);
    let ids: Vec<&str> = rows.iter().map(|(_, e)| e.event_id.as_str()).collect();
    assert_eq!(ids, ["z-first", "a-second"]);
    assert_eq!(rows[0].1.retry_count, 2);
    // status survived: only the pending one is due for redelivery
    let pending: Vec<String> = s
        .pending_older_than(0)
        .into_iter()
        .map(|e| e.event_id)
        .collect();
    assert_eq!(pending, ["z-first"]);
    drop(s);
    let c = rusqlite::Connection::open(dir.join("events.db")).unwrap();
    let v: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, 1);
}

#[test]
fn newer_schema_is_refused() {
    let dir = tmp_dir("newer");
    {
        let c = rusqlite::Connection::open(dir.join("events.db")).unwrap();
        c.execute_batch("PRAGMA user_version = 99;").unwrap();
    }
    let err = EventStore::new(&dir)
        .err()
        .expect("must refuse")
        .to_string();
    assert!(err.contains("newer"), "{err}");
}
