use crate::proto::vynkor::Event;
use crate::utils::sync::recover_poison;
use rusqlite::{params, Connection};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

pub struct EventStore {
    conn: Mutex<Connection>,
    epoch: String,
}

/// events.db schema version (PRAGMA user_version). 1 = FND-10: rows carry
/// a never-reused `seq` (stream cursor) and a `meta` table holds the epoch.
const SCHEMA_VERSION: i64 = 1;

const SCHEMA_V1: &str = "
    CREATE TABLE IF NOT EXISTS events (
        seq          INTEGER PRIMARY KEY AUTOINCREMENT,
        event_id     TEXT NOT NULL UNIQUE,
        event_type   TEXT NOT NULL,
        payload_json BLOB NOT NULL,
        status       TEXT NOT NULL DEFAULT 'pending',
        created_at   INTEGER NOT NULL,
        retry_count  INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS events_status_created ON events(status, created_at);
    CREATE TABLE IF NOT EXISTS meta (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );";

fn migrate(conn: &Connection) -> anyhow::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        anyhow::bail!(
            "events.db schema {version} is newer than this kernel understands \
             ({SCHEMA_VERSION}); refusing to open it — upgrade vyn"
        );
    }
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    let legacy: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='events'",
        [],
        |r| r.get::<_, i64>(0),
    )? > 0;
    // v0 → v1: rebuild the table (SQLite cannot add an AUTOINCREMENT key in
    // place); kept rows get seqs in their original insertion order
    let sql = if legacy {
        format!(
            "BEGIN;
             ALTER TABLE events RENAME TO events_v0;
             DROP INDEX IF EXISTS events_status_created;
             {SCHEMA_V1}
             INSERT INTO events (event_id, event_type, payload_json, status, created_at, retry_count)
                 SELECT event_id, event_type, payload_json, status, created_at, retry_count
                 FROM events_v0 ORDER BY rowid;
             DROP TABLE events_v0;
             PRAGMA user_version = {SCHEMA_VERSION};
             COMMIT;"
        )
    } else {
        format!("BEGIN; {SCHEMA_V1} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;")
    };
    conn.execute_batch(&sql)?;
    Ok(())
}

fn epoch(conn: &Connection) -> anyhow::Result<String> {
    use rand::Rng;
    let mut b = [0u8; 8];
    rand::rng().fill_bytes(&mut b);
    let fresh: String = b.iter().map(|x| format!("{x:02x}")).collect();
    conn.execute(
        "INSERT OR IGNORE INTO meta (key, value) VALUES ('epoch', ?1)",
        params![fresh],
    )?;
    Ok(conn.query_row("SELECT value FROM meta WHERE key='epoch'", [], |r| r.get(0))?)
}

impl EventStore {
    pub fn new(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;

        // S2: reject world-writable dirs — a local user could pre-create the
        // path and forge pending events. We check for write access rather than
        // strict UID ownership to work in sandboxed test environments.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(data_dir)?;
            let mode = meta.permissions().mode() & 0o777;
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
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        migrate(&conn)?;
        let epoch = epoch(&conn)?;
        Ok(EventStore {
            conn: Mutex::new(conn),
            epoch,
        })
    }

    /// This store's identity: a fresh events.db gets a new one, so a cursor
    /// from a wiped or replaced store is recognised as foreign (FND-10).
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Highest seq assigned so far (0 when nothing was ever stored).
    /// AUTOINCREMENT: seqs never go back, even after prune empties the table.
    pub fn head_seq(&self) -> u64 {
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        conn.query_row(
            "SELECT seq FROM sqlite_sequence WHERE name='events'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|v| v.max(0) as u64)
        .unwrap_or(0)
    }

    /// Lowest seq still stored, if any (replay gap detection).
    pub fn oldest_seq(&self) -> Option<u64> {
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        conn.query_row("SELECT MIN(seq) FROM events", [], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .ok()
        .flatten()
        .map(|v| v.max(0) as u64)
    }

    /// Up to `limit` stored events with seq > `after`, in seq order, whatever
    /// their delivery status: a stream subscriber's progress is its own cursor,
    /// not the shared delivered mark.
    pub fn events_after(&self, after: u64, limit: usize) -> Vec<(u64, Event)> {
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        let mut stmt = match conn.prepare_cached(
            "SELECT seq, event_id, event_type, payload_json, retry_count \
             FROM events WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        ) {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "EventStore: events_after prepare failed");
                return vec![];
            }
        };
        let rows = stmt.query_map(params![after as i64, limit as i64], |row| {
            Ok((
                row.get::<_, i64>(0)? as u64,
                Event {
                    event_id: row.get(1)?,
                    event_type: row.get(2)?,
                    payload_json: row.get(3)?,
                    retry_count: row.get::<_, i64>(4)? as u32,
                    ..Default::default()
                },
            ))
        });
        match rows {
            Ok(mapped) => mapped.filter_map(|r| r.ok()).collect(),
            Err(e) => {
                warn!(error = %e, "EventStore: events_after query failed");
                vec![]
            }
        }
    }

    pub async fn events_after_async(
        self: &Arc<Self>,
        after: u64,
        limit: usize,
    ) -> Vec<(u64, Event)> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.events_after(after, limit))
            .await
            .unwrap_or_default()
    }

    pub fn get_meta(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        conn.query_row("SELECT value FROM meta WHERE key=?1", params![key], |r| {
            r.get(0)
        })
        .ok()
    }

    pub fn set_meta(&self, key: &str, value: &str) {
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        if let Err(e) = conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        ) {
            warn!(key, error = %e, "EventStore: set_meta failed");
        }
    }

    pub async fn set_meta_async(self: &Arc<Self>, key: String, value: String) {
        let store = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || store.set_meta(&key, &value)).await;
    }

    /// Persist event as pending. Idempotent: re-inserting the same event_id is a no-op.
    pub fn persist(&self, event: &Event) {
        self.persist_new(event);
    }

    /// [`EventStore::persist`], reporting whether the row is new:
    /// `Some(false)` for an id already stored, `None` for a failed insert.
    pub fn persist_new(&self, event: &Event) -> Option<bool> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let conn = self.conn.lock().unwrap_or_else(recover_poison);
        match conn.execute(
            "INSERT OR IGNORE INTO events \
             (event_id, event_type, payload_json, status, created_at, retry_count) \
             VALUES (?1, ?2, ?3, 'pending', ?4, 0)",
            params![event.event_id, event.event_type, event.payload_json, now],
        ) {
            Ok(n) => Some(n == 1),
            Err(e) => {
                warn!(event_id = %event.event_id, error = %e, "EventStore: persist failed");
                None
            }
        }
    }

    pub async fn persist_new_async(self: &Arc<Self>, event: Event) -> Option<bool> {
        let store = Arc::clone(self);
        tokio::task::spawn_blocking(move || store.persist_new(&event))
            .await
            .ok()
            .flatten()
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
                ..Default::default()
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
