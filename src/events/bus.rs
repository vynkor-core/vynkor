use crate::api::display::device_os_str;
use crate::events::store::EventStore;
use crate::ipc::connection::out_frame;
use crate::ipc::connection::Outbound;
use crate::ipc::framing::build_frame;
use crate::ipc::framing::Frame;
use crate::ipc::protocol::kernel_message_id;
use crate::plugins::registry::PluginRegistry;
use crate::proto::vynkor::{envelope, Envelope, Event};
use dashmap::DashMap;
use metrics::counter;
use prost::Message;
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

/// FND-10: the first frame of every stream subscription carries this event
/// type and the stream's start cursor, so a subscriber that has never seen an
/// event still has a position to resume from. Never published on the bus.
pub const EVENT_CURSOR_TYPE: &str = "system.event_cursor";

/// stored events read per store query while a stream catches up
const STREAM_BATCH: usize = 256;

/// One ordered, resumable subscription (FND-10). Its task tails the event
/// store by seq and owns delivery for this subscriber; the subscriber is not
/// in the fan-out maps, so nothing reaches it twice.
struct Stream {
    patterns: Arc<Mutex<HashSet<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct EventBus {
    // event_type → set of plugin_ids
    subscriptions: DashMap<String, HashSet<String>>,
    // plugin_id → set of event_types (for fast unsubscribe_all)
    by_plugin: DashMap<String, HashSet<String>>,
    // decided once (orchestrator attaches after EventStore::new succeeds);
    // the caller's Arc stays authoritative — swapping it broke test harnesses
    store: OnceLock<Option<Arc<EventStore>>>,
    // plugin_id → its stream subscription (FND-10)
    streams: DashMap<String, Stream>,
    // bumped after every persisted publish; stream tasks wait on it
    head: watch::Sender<u64>,
    // bumped on every subscription change; the client bridge mirrors
    // the subscription set to the host
    generation: watch::Sender<u64>,
}

impl EventBus {
    pub fn new() -> Self {
        EventBus {
            subscriptions: DashMap::new(),
            by_plugin: DashMap::new(),
            store: OnceLock::new(),
            streams: DashMap::new(),
            head: watch::Sender::new(0),
            generation: watch::Sender::new(0),
        }
    }

    pub fn with_store(store: Arc<EventStore>) -> Self {
        EventBus {
            subscriptions: DashMap::new(),
            by_plugin: DashMap::new(),
            store: OnceLock::from(Some(store)),
            streams: DashMap::new(),
            head: watch::Sender::new(0),
            generation: watch::Sender::new(0),
        }
    }

    /// first attach wins; later calls are no-ops
    pub fn set_store(&self, store: Arc<EventStore>) {
        let _ = self.store.set(Some(store));
    }

    fn event_store(&self) -> Option<Arc<EventStore>> {
        self.store.get().and_then(|s| s.clone())
    }

    pub fn subscribe(&self, plugin_id: &str, event_types: Vec<String>) {
        for event_type in &event_types {
            self.subscriptions
                .entry(event_type.clone())
                .or_default()
                .insert(plugin_id.to_string());
        }
        self.by_plugin
            .entry(plugin_id.to_string())
            .or_default()
            .extend(event_types);
        self.bump_generation();
    }

    fn bump_generation(&self) {
        self.generation.send_modify(|g| *g = g.wrapping_add(1));
    }

    /// Changes whenever any subscription is added or removed.
    pub fn watch_subscriptions(&self) -> watch::Receiver<u64> {
        self.generation.subscribe()
    }

    /// Every pattern some fan-out subscriber currently holds.
    pub fn subscribed_patterns(&self) -> Vec<String> {
        self.subscriptions
            .iter()
            .filter(|e| !e.value().is_empty())
            .map(|e| e.key().clone())
            .collect()
    }

    /// FND-10: ordered, resumable delivery for `plugin_id`. `since` is
    /// `"now"` (start at the store's end) or a cursor from a previous
    /// stream. A second call while the stream runs only adds patterns.
    /// Returns false when there is no event store — the caller falls back
    /// to a plain live subscription.
    pub fn subscribe_stream(
        &self,
        plugin_id: &str,
        event_types: Vec<String>,
        since: &str,
        tx: mpsc::Sender<Outbound>,
    ) -> bool {
        let Some(store) = self.event_store() else {
            return false;
        };
        match self.streams.entry(plugin_id.to_string()) {
            dashmap::mapref::entry::Entry::Occupied(e) => {
                e.get()
                    .patterns
                    .lock()
                    .unwrap_or_else(crate::utils::sync::recover_poison)
                    .extend(event_types);
            }
            dashmap::mapref::entry::Entry::Vacant(v) => {
                let patterns = Arc::new(Mutex::new(event_types.into_iter().collect()));
                let task = tokio::spawn(run_stream(
                    store,
                    plugin_id.to_string(),
                    Arc::clone(&patterns),
                    since.to_string(),
                    self.head.subscribe(),
                    tx,
                ));
                v.insert(Stream { patterns, task });
            }
        }
        true
    }

    /// `plugin_id` has a stream subscription open.
    pub fn has_stream(&self, plugin_id: &str) -> bool {
        self.streams.contains_key(plugin_id)
    }

    /// Persist and deliver an event that arrived from another kernel
    /// (FND-10), keeping its id and type. A replayed duplicate is dropped
    /// here: the store already has its id.
    pub async fn publish_remote(&self, event: Event, registry: &PluginRegistry) {
        if let Some(store) = self.event_store() {
            match store.persist_new_async(event.clone()).await {
                Some(true) => self.head.send_modify(|h| *h = h.wrapping_add(1)),
                Some(false) => {
                    debug!(event_id = %event.event_id, "remote event already stored, skipped");
                    return;
                }
                // not stored: still deliver live, a replay may duplicate it
                None => {}
            }
        }
        self.deliver(event, registry).await;
    }

    pub async fn load_meta(&self, key: &str) -> Option<String> {
        let store = self.event_store()?;
        let key = key.to_string();
        tokio::task::spawn_blocking(move || store.get_meta(&key))
            .await
            .ok()
            .flatten()
    }

    pub async fn save_meta(&self, key: &str, value: &str) {
        if let Some(store) = self.event_store() {
            store
                .set_meta_async(key.to_string(), value.to_string())
                .await;
        }
    }

    pub fn unsubscribe(&self, plugin_id: &str, event_types: Vec<String>) {
        for event_type in &event_types {
            if let Some(mut subs) = self.subscriptions.get_mut(event_type) {
                subs.remove(plugin_id);
            }
        }
        if let Some(mut types) = self.by_plugin.get_mut(plugin_id) {
            for t in &event_types {
                types.remove(t);
            }
        }
        if let Some(stream) = self.streams.get(plugin_id) {
            let mut p = stream
                .patterns
                .lock()
                .unwrap_or_else(crate::utils::sync::recover_poison);
            for t in &event_types {
                p.remove(t);
            }
        }
        self.bump_generation();
    }

    pub fn unsubscribe_all(&self, plugin_id: &str) {
        if let Some((_, types)) = self.by_plugin.remove(plugin_id) {
            for event_type in types {
                if let Some(mut subs) = self.subscriptions.get_mut(&event_type) {
                    subs.remove(plugin_id);
                }
            }
        }
        // dropping the Stream aborts its task
        self.streams.remove(plugin_id);
        self.bump_generation();
    }

    pub fn subscribers(&self, event_type: &str) -> Vec<String> {
        self.subscriptions
            .get(event_type)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub async fn publish(&self, event: Event, registry: &PluginRegistry) {
        if let Some(store) = self.event_store() {
            store.persist_async(event.clone()).await;
            self.head.send_modify(|h| *h = h.wrapping_add(1));
        }
        self.deliver_or_settle(event, registry).await;
    }

    /// Deliver event to subscribers without persisting to store. Used by retry worker.
    pub async fn redeliver(&self, event: Event, registry: &PluginRegistry) {
        self.deliver_or_settle(event, registry).await;
    }

    /// An event nobody subscribes to can never be acked, so leaving it
    /// `pending` only lets the retry worker drive it to `dead` — the bulk of
    /// the dead rows in a real events.db. Settle it as delivered instead;
    /// stream subscribers replay by sequence, not by status.
    async fn deliver_or_settle(&self, event: Event, registry: &PluginRegistry) {
        let event_id = event.event_id.clone();
        if !self.deliver(event, registry).await {
            if let Some(store) = self.event_store() {
                store.mark_delivered_async(event_id).await;
            }
        }
    }

    /// Returns whether the event had any subscriber at all.
    async fn deliver(&self, event: Event, registry: &PluginRegistry) -> bool {
        let mut targets: HashSet<String> = HashSet::new();

        if let Some(subs) = self.subscriptions.get(&event.event_type) {
            targets.extend(subs.iter().cloned());
        }
        // "*" and narrower patterns (`plugin.mqtt.*`, `plugin.*.x`)
        for entry in self.subscriptions.iter() {
            let pattern = entry.key();
            if pattern.contains('*') && crate::events::pattern::matches(pattern, &event.event_type)
            {
                targets.extend(entry.value().iter().cloned());
            }
        }

        if targets.is_empty() {
            debug!(event_type = %event.event_type, "event published with no subscribers");
            return false;
        }

        let event_type = event.event_type.clone();
        // Encoded once per publish; each subscriber below gets an Arc clone
        // (refcount bump) of these bytes, not its own copy.
        let Some((message_id, payload)) = event_payload(event) else {
            return true;
        };

        for plugin_id in targets {
            match registry.get(&plugin_id) {
                Some(entry) => {
                    let frame = build_frame(&plugin_id, 0, payload.clone());
                    // Non-blocking send: a slow/full subscriber must not stall the
                    // publisher or any other subscriber in this fan-out loop.
                    match entry.write_tx.try_send(out_frame(frame)) {
                        Ok(()) => {
                            debug!(
                                message_id = %message_id,
                                sender_id = "kernel",
                                target = %plugin_id,
                                hop = 1,
                                event_type = %event_type,
                                "event delivered to subscriber"
                            );
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            // receiver dropped — plugin is disconnecting
                            counter!("events_dropped_total", "reason" => "channel_closed")
                                .increment(1);
                        }
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            warn!(
                                plugin_id = %plugin_id,
                                event_type = %event_type,
                                "event dropped: subscriber write channel full"
                            );
                            counter!("events_dropped_total", "reason" => "slow_subscriber")
                                .increment(1);
                        }
                    }
                }
                None => {
                    warn!(
                        plugin_id = %plugin_id,
                        event_type = %event_type,
                        "event dropped: subscriber not in registry"
                    );
                    counter!("events_dropped_total", "reason" => "unregistered").increment(1);
                }
            }
        }
        true
    }
}

/// D-10: the bus builds a fresh envelope per delivery (nothing to preserve
/// from a publisher that never stamped one) — stamp the trace header so each
/// delivered event is a traceable hop with the same kernel-wide id space as
/// build_outbound.
fn event_payload(event: Event) -> Option<(String, Arc<[u8]>)> {
    let env = Envelope {
        message_id: kernel_message_id(),
        sender_id: "kernel".to_string(),
        timestamp: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        payload: Some(envelope::Payload::Event(event)),
    };
    let mut payload = Vec::new();
    env.encode(&mut payload).ok()?;
    Some((env.message_id, payload.into()))
}

fn event_frame(target: &str, event: Event) -> Option<Frame> {
    let (_, payload) = event_payload(event)?;
    Some(build_frame(target, 0, payload))
}

pub fn format_cursor(epoch: &str, seq: u64) -> String {
    format!("{epoch}:{seq}")
}

/// Where a stream starts: after `since` when it is a cursor of this store,
/// at the store's end for "now", at the oldest stored event for a cursor
/// from another (wiped, replaced) store.
fn stream_start(store: &EventStore, since: &str, plugin_id: &str) -> u64 {
    let head = store.head_seq();
    if since.is_empty() || since == "now" {
        return head;
    }
    let parsed = since
        .rsplit_once(':')
        .and_then(|(epoch, seq)| Some((epoch, seq.parse::<u64>().ok()?)));
    match parsed {
        Some((epoch, seq)) if epoch == store.epoch() => {
            if seq > head {
                warn!(
                    plugin_id,
                    since, head, "stream cursor is ahead of the store, starting at its end"
                );
                return head;
            }
            if store.oldest_seq().is_some_and(|oldest| oldest > seq + 1) {
                warn!(
                    plugin_id,
                    since, "stream cursor predates retention, some events were pruned"
                );
            }
            seq
        }
        _ => {
            info!(
                plugin_id,
                since, "stream cursor is from another event store, replaying all stored events"
            );
            0
        }
    }
}

async fn run_stream(
    store: Arc<EventStore>,
    plugin_id: String,
    patterns: Arc<Mutex<HashSet<String>>>,
    since: String,
    mut head: watch::Receiver<u64>,
    tx: mpsc::Sender<Outbound>,
) {
    let mut seq = {
        let (store, since, id) = (Arc::clone(&store), since.clone(), plugin_id.clone());
        match tokio::task::spawn_blocking(move || stream_start(&store, &since, &id)).await {
            Ok(s) => s,
            Err(_) => return,
        }
    };
    let epoch = store.epoch().to_string();
    let marker = Event {
        event_type: EVENT_CURSOR_TYPE.to_string(),
        cursor: format_cursor(&epoch, seq),
        ..Default::default()
    };
    // awaited sends: a stream is ordered and lossless, so a slow subscriber
    // stalls only its own task, never the publisher
    let send = |ev: Event| {
        let tx = tx.clone();
        let target = plugin_id.clone();
        async move {
            match event_frame(&target, ev) {
                Some(frame) => tx
                    .send(crate::ipc::connection::out_frame(frame))
                    .await
                    .is_ok(),
                None => true,
            }
        }
    };
    if !send(marker).await {
        return;
    }
    debug!(plugin_id = %plugin_id, seq, "event stream started");
    loop {
        head.borrow_and_update();
        let batch = store.events_after_async(seq, STREAM_BATCH).await;
        let full = batch.len() == STREAM_BATCH;
        for (s, mut ev) in batch {
            seq = s;
            let wanted = patterns
                .lock()
                .unwrap_or_else(crate::utils::sync::recover_poison)
                .iter()
                .any(|p| crate::events::pattern::matches(p, &ev.event_type));
            if !wanted {
                continue;
            }
            ev.cursor = format_cursor(&epoch, s);
            ev.retry_count = 0;
            if !send(ev).await {
                return;
            }
        }
        if full {
            continue;
        }
        if head.changed().await.is_err() {
            return;
        }
    }
}

pub async fn run_retry_worker(
    store: Arc<EventStore>,
    bus: Arc<EventBus>,
    registry: Arc<PluginRegistry>,
    max_retries: u32,
    retention_secs: u64,
) {
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        // PERF-2: the whole SQLite sweep (pending scan + retry bump + prune)
        // runs in one blocking task — none of it touches a tokio worker.
        // Redelivery below stays async; bumping retries before redelivery
        // preserves the original per-event order.
        let (pending, pruned) = tokio::task::spawn_blocking({
            let store = Arc::clone(&store);
            move || {
                let pending = store.pending_older_than(10);
                for event in &pending {
                    store.increment_retry_or_dead(&event.event_id, max_retries);
                }
                (pending, store.prune(retention_secs))
            }
        })
        .await
        .unwrap_or_default();
        for event in pending {
            bus.redeliver(event, &registry).await;
        }
        if pruned > 0 {
            debug!(count = pruned, "EventStore: pruned terminal events");
        }
    }
}

// D-04: payload for system.plugin_joined/plugin_left. serde_json (not format!)
// because device_id/capabilities arrive off the wire unvalidated — a raw
// format! splice would be a JSON-injection vector. Looked up via the registry
// because the caller still holds the entry at publish time.
/// `system.plugin_left` for `plugin_id`; `payload` from
/// `plugin_lifecycle_payload`, taken while the plugin was still registered.
pub fn plugin_left_event(plugin_id: &str, payload: Vec<u8>) -> Event {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    Event {
        event_id: format!("sys-left-{plugin_id}-{now_ms}"),
        event_type: "system.plugin_left".to_string(),
        payload_json: payload,
        retry_count: 0,
        ..Default::default()
    }
}

pub fn plugin_lifecycle_payload(registry: &PluginRegistry, plugin_id: &str) -> Vec<u8> {
    let device_id = registry
        .get(plugin_id)
        .map(|e| e.device_id.clone())
        .unwrap_or_default();
    let (os, capabilities) = match registry.get_device(&device_id) {
        Some(dev) => (device_os_str(dev.os).to_string(), dev.capabilities),
        None => ("unspecified".to_string(), vec![]),
    };
    // D-08: surface action_specs so clients can enumerate callable actions
    // from the joined event. Registry data only — the kernel never
    // interprets params_schema.
    let action_specs: Vec<serde_json::Value> = registry
        .get(plugin_id)
        .map(|e| e.manifest.action_specs.clone())
        .unwrap_or_default()
        .iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "description": s.description,
                "params_schema": s.params_schema,
                "risk": crate::plugins::registry::action_risk_str(s.risk),
                "requires_confirmation": s.requires_confirmation,
            })
        })
        .collect();
    serde_json::json!({
        "plugin_id": plugin_id,
        "device_id": device_id,
        "os": os,
        "capabilities": capabilities,
        "action_specs": action_specs,
    })
    .to_string()
    .into_bytes()
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}
