use crate::proto::vynkor::Event;
use crate::utils::sync::recover_poison;
use rusqlite::{params, Connection};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

pub struct EventStore {
    conn: Mutex<Connection>,
}

impl EventStore {
    pub fn new(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;

        // S2: reject world-writable dirs — a local user could pre-create the
        // path and forge pending events. We check for write access rather than
        // strict UID ownership to work in sandboxed test environments.
        #[cfg(unix)]
        {
            use std::os::linux::fs::MetadataExt;
            let meta = std::fs::metadata(data_dir)?;
            let mode = meta.st_mode() & 0o777;
            if mode & 0o002 != 0 {
                anyhow::bail!(
                    "data_dir {} is world-writable (mode {:o}), refusing — event store is forgeable",
                    data_dir.display(),
                    mode
                );
            }
        }

        let db_path = data_dir.join("events.db");
        let conn = Connection::open(&db_path)?;
        // PERF-4: the default rollback journal with synchronous=FULL fsyncs
        // every single-row INSERT/UPDATE (~10 ms each on ext4), and the
        // router awaits the persist of every published event. WAL with
        // synchronous=NORMAL survives a kernel crash; a power cut can drop
        // the last commits, which for an event outbox means a few events
        // not redelivered — acceptable, they were already delivered live.
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS events (
                event_id    TEXT PRIMARY KEY,
                event_type  TEXT NOT NULL,
                payload_json BLOB NOT NULL,
                status      TEXT NOT NULL DEFAULT 'pending',
                created_at  INTEGER NOT NULL,
                retry_count INTEGER NOT NULL DEFAULT 0
            );
             CREATE INDEX IF NOT EXISTS events_status_created
                ON events(status, created_at);",
        )?;
        Ok(EventStore {
            conn: Mutex::new(conn),
        })
    }

    /// Persist event as pending. Idempotent: re-inserting the same event_id is a no-op.
    pub fn persist(&self, event: &Event) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        if let Err(e) = conn.execute(
            "INSERT OR IGNORE INTO events \
             (event_id, event_type, payload_json, status, created_at, retry_count) \
             VALUES (?1, ?2, ?3, 'pending', ?4, 0)",
            params![event.event_id, event.event_type, event.payload_json, now],
        ) {
            warn!(event_id = %event.event_id, error = %e, "EventStore: persist failed");
        }
    }

    pub fn mark_delivered(&self, event_id: &str) {
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        if let Err(e) = conn.execute(
            "UPDATE events SET status='delivered' WHERE event_id=?1",
            params![event_id],
        ) {
            warn!(event_id = %event_id, error = %e, "EventStore: mark_delivered failed");
        }
    }

    /// Return events with status='pending' created more than `age_secs` seconds ago.
    pub fn pending_older_than(&self, age_secs: u64) -> Vec<Event> {
        let threshold = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(age_secs) as i64;

        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        let mut stmt = match conn.prepare(
            "SELECT event_id, event_type, payload_json, retry_count \
             FROM events WHERE status='pending' AND created_at <= ?1",
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![threshold], |row| {
            Ok(Event {
                event_id: row.get(0)?,
                event_type: row.get(1)?,
                payload_json: row.get(2)?,
                retry_count: row.get::<_, i64>(3)? as u32,
            })
        });
        // Graceful on error: a failed query must not panic — it runs while the
        // conn Mutex is held, which would poison it and brick the whole store.
        match rows {
            Ok(mapped) => mapped.filter_map(|r| r.ok()).collect(),
            Err(e) => {
                warn!(error = %e, "EventStore: pending query failed");
                vec![]
            }
        }
    }

    /// Delete terminal events (delivered or dead) whose created_at is older than
    /// `retention_secs`. Keeps the table bounded — without this, delivered/dead
    /// rows accumulate forever. Pending events are never pruned. Returns the
    /// number of rows removed.
    pub fn prune(&self, retention_secs: u64) -> usize {
        let cutoff = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(retention_secs) as i64;

        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        match conn.execute(
            "DELETE FROM events \
             WHERE status IN ('delivered', 'dead') AND created_at <= ?1",
            params![cutoff],
        ) {
            Ok(n) => n,
            Err(e) => {
                warn!(error = %e, "EventStore: prune failed");
                0
            }
        }
    }

    /// Increment retry_count by 1. If count reaches max_retries, mark the event 'dead'.
    pub fn increment_retry_or_dead(&self, event_id: &str, max_retries: u32) {
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        let _ = conn.execute(
            "UPDATE events SET retry_count = retry_count + 1 WHERE event_id = ?1",
            params![event_id],
        );
        let _ = conn.execute(
            "UPDATE events SET status='dead' WHERE event_id=?1 AND retry_count >= ?2",
            params![event_id, max_retries as i64],
        );
    }

    // PERF-2 async entry points: rusqlite is blocking disk I/O, so async
    // callers go through spawn_blocking instead of stalling a tokio worker.
    // Completion is awaited on purpose — the outbox requires
    // persist-before-deliver ordering and a delivered-mark must not race
    // process exit.
    pub async fn persist_async(self: &Arc<Self>, event: Event) {
        let _ = tokio::task::spawn_blocking({
            let store = Arc::clone(self);
            move || store.persist(&event)
        })
        .await;
    }

    pub async fn mark_delivered_async(self: &Arc<Self>, event_id: String) {
        let _ = tokio::task::spawn_blocking({
            let store = Arc::clone(self);
            move || store.mark_delivered(&event_id)
        })
        .await;
    }

    /// Like [`EventStore::mark_delivered_async`] without waiting: the router
    /// handles every EventAck inline, and the event row was persisted before
    /// delivery, so the mark cannot overtake its insert. A mark lost to a
    /// crash only means one redundant redelivery.
    pub fn mark_delivered_detached(self: &Arc<Self>, event_id: String) {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.mark_delivered(&event_id));
    }
}
