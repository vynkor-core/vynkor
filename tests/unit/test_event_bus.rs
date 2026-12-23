use prost::Message;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use vynkor::events::bus::EventBus;
use vynkor::ipc::framing::Frame;
use vynkor::plugins::registry::PluginRegistry;
use vynkor::proto::vynkor::{envelope, Envelope, Event, PluginManifest};

fn empty_frame() -> Frame {
    Frame {
        magic: 0,
        flags: 0,
        length: 0,
        target: [0u8; 32],
        crc32: 0,
        payload: vec![].into(),
        mac: None,
    }
}

fn make_registry() -> Arc<PluginRegistry> {
    Arc::new(PluginRegistry::new())
}

fn register_plugin(
    registry: &PluginRegistry,
    plugin_id: &str,
    conn_id: u64,
) -> mpsc::Receiver<vynkor::ipc::connection::Outbound> {
    let (tx, rx) = mpsc::channel(16);
    registry
        .register(
            plugin_id.to_string(),
            conn_id,
            PluginManifest::default(),
            tx,
            "",
            "",
        )
        .unwrap();
    rx
}

fn make_event(event_type: &str) -> Event {
    Event {
        event_id: "ev-1".to_string(),
        event_type: event_type.to_string(),
        payload_json: b"{}".to_vec(),
        retry_count: 0,
        ..Default::default()
    }
}

fn decode_event_from_frame(item: vynkor::ipc::connection::Outbound) -> Event {
    let frame = match item {
        vynkor::ipc::connection::Outbound::Frame(f) => *f,
        _ => panic!("expected Outbound::Frame"),
    };
    let env = Envelope::decode(frame.payload.as_ref()).expect("decode envelope");
    match env.payload {
        Some(envelope::Payload::Event(e)) => e,
        other => panic!("expected Event, got {:?}", other),
    }
}

// ── tests ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn slow_subscriber_does_not_block_publish_to_others() {
    let bus = EventBus::new();
    let registry = make_registry();

    // slow subscriber: capacity-1 channel, pre-filled and never drained (keep the
    // receiver alive so the channel stays open and full).
    let (slow_tx, _slow_rx) = mpsc::channel::<vynkor::ipc::connection::Outbound>(1);
    slow_tx
        .send(vynkor::ipc::connection::out_frame(empty_frame()))
        .await
        .unwrap();
    registry
        .register(
            "slow".to_string(),
            1,
            PluginManifest::default(),
            slow_tx,
            "",
            "",
        )
        .unwrap();

    // healthy subscriber
    let mut fast_rx = register_plugin(&registry, "fast", 2);

    bus.subscribe("slow", vec!["e".to_string()]);
    bus.subscribe("fast", vec!["e".to_string()]);

    // publish must complete promptly (the stuck subscriber is dropped after the
    // send timeout) — with an unbounded send it would block forever.
    tokio::time::timeout(
        Duration::from_secs(2),
        bus.publish(make_event("e"), &registry),
    )
    .await
    .expect("publish must not block on a stuck subscriber");

    let frame = tokio::time::timeout(Duration::from_millis(500), fast_rx.recv())
        .await
        .expect("fast subscriber must receive")
        .expect("channel open");
    assert_eq!(decode_event_from_frame(frame).event_type, "e");
}

#[tokio::test]
async fn publish_delivers_event_to_subscriber() {
    let bus = EventBus::new();
    let registry = make_registry();
    let mut rx = register_plugin(&registry, "listener", 1);

    bus.subscribe("listener", vec!["alarm.fired".to_string()]);
    bus.publish(make_event("alarm.fired"), &registry).await;

    let frame = rx.recv().await.expect("frame must arrive");
    let ev = decode_event_from_frame(frame);
    assert_eq!(ev.event_type, "alarm.fired");
}

#[tokio::test]
async fn unsubscribe_stops_delivery() {
    let bus = EventBus::new();
    let registry = make_registry();
    let mut rx = register_plugin(&registry, "listener", 1);

    bus.subscribe("listener", vec!["alarm.fired".to_string()]);
    bus.unsubscribe("listener", vec!["alarm.fired".to_string()]);
    bus.publish(make_event("alarm.fired"), &registry).await;

    // channel should be empty — nothing arrives
    assert!(
        rx.try_recv().is_err(),
        "no frame expected after unsubscribe"
    );
}

#[tokio::test]
async fn wildcard_subscriber_receives_all_events() {
    let bus = EventBus::new();
    let registry = make_registry();
    let mut rx = register_plugin(&registry, "watcher", 1);

    bus.subscribe("watcher", vec!["*".to_string()]);
    bus.publish(make_event("system.plugin_joined"), &registry)
        .await;
    bus.publish(make_event("alarm.fired"), &registry).await;

    let f1 = rx.recv().await.expect("first event");
    let f2 = rx.recv().await.expect("second event");
    assert_eq!(
        decode_event_from_frame(f1).event_type,
        "system.plugin_joined"
    );
    assert_eq!(decode_event_from_frame(f2).event_type, "alarm.fired");
}

#[tokio::test]
async fn unsubscribe_all_removes_all_subscriptions() {
    let bus = EventBus::new();
    let registry = make_registry();
    let mut rx = register_plugin(&registry, "p", 1);

    bus.subscribe("p", vec!["a".to_string(), "b".to_string()]);
    bus.unsubscribe_all("p");
    bus.publish(make_event("a"), &registry).await;
    bus.publish(make_event("b"), &registry).await;

    assert!(rx.try_recv().is_err(), "no frames after unsubscribe_all");
}

#[tokio::test]
async fn publish_to_unsubscribed_event_does_not_panic() {
    let bus = EventBus::new();
    let registry = make_registry();
    // no subscribers registered
    bus.publish(make_event("ghost.event"), &registry).await;
    // reaching here without panic = pass
}

#[tokio::test]
async fn multiple_subscribers_all_receive_event() {
    let bus = EventBus::new();
    let registry = make_registry();
    let mut rx1 = register_plugin(&registry, "p1", 1);
    let mut rx2 = register_plugin(&registry, "p2", 2);

    bus.subscribe("p1", vec!["tick".to_string()]);
    bus.subscribe("p2", vec!["tick".to_string()]);
    bus.publish(make_event("tick"), &registry).await;

    assert!(rx1.recv().await.is_some(), "p1 must get event");
    assert!(rx2.recv().await.is_some(), "p2 must get event");
}

#[tokio::test]
async fn publish_to_many_stuck_subscribers_does_not_multiply_delay() {
    let bus = EventBus::new();
    let registry = make_registry();

    for i in 0..5u64 {
        let (stuck_tx, _stuck_rx) = mpsc::channel::<vynkor::ipc::connection::Outbound>(1);
        stuck_tx
            .send(vynkor::ipc::connection::out_frame(empty_frame()))
            .await
            .unwrap();
        registry
            .register(
                format!("stuck{i}"),
                i,
                PluginManifest::default(),
                stuck_tx,
                "",
                "",
            )
            .unwrap();
        bus.subscribe(&format!("stuck{i}"), vec!["e".to_string()]);
    }

    let start = std::time::Instant::now();
    bus.publish(make_event("e"), &registry).await;
    assert!(
        start.elapsed() < Duration::from_millis(50),
        "publish to 5 stuck subscribers must not cost 5 * 50ms, took {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn delivered_event_carries_trace_header() {
    let bus = EventBus::new();
    let registry = make_registry();
    let mut rx = register_plugin(&registry, "listener", 1);

    bus.subscribe("listener", vec!["alarm.fired".to_string()]);
    bus.publish(make_event("alarm.fired"), &registry).await;

    let item = rx.recv().await.expect("frame must arrive");
    let frame = match item {
        vynkor::ipc::connection::Outbound::Frame(f) => *f,
        _ => panic!("expected Outbound::Frame"),
    };
    let env = Envelope::decode(frame.payload.as_ref()).expect("decode envelope");

    // D-10: the bus builds a fresh envelope — it must stamp the trace header
    // so each delivered event is a traceable hop.
    assert!(
        env.message_id.starts_with("k-"),
        "kernel-stamped trace id expected, got {:?}",
        env.message_id
    );
    assert_eq!(env.sender_id, "kernel");
    assert!(env.timestamp > 0, "timestamp must be stamped");
    assert!(
        matches!(env.payload, Some(envelope::Payload::Event(_))),
        "expected Event payload, got {:?}",
        env.payload
    );
}

// ── FND-10: stream subscriptions ─────────────────────────────────────────────

fn store_bus(tag: &str) -> EventBus {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("vynkor_bus_fnd10_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = vynkor::events::store::EventStore::new(&dir).unwrap();
    EventBus::with_store(Arc::new(store))
}

fn typed(id: &str, event_type: &str) -> Event {
    Event {
        event_id: id.to_string(),
        event_type: event_type.to_string(),
        payload_json: b"{}".to_vec(),
        ..Default::default()
    }
}

async fn next(rx: &mut mpsc::Receiver<vynkor::ipc::connection::Outbound>) -> Event {
    let item = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("stream frame timed out")
        .expect("stream closed");
    decode_event_from_frame(item)
}

#[tokio::test]
async fn stream_from_now_sends_marker_then_matching_events_in_order() {
    let bus = store_bus("from_now");
    let registry = make_registry();
    bus.publish(typed("before", "plugin.a.x"), &registry).await;

    let (tx, mut rx) = mpsc::channel(16);
    assert!(bus.subscribe_stream("dev", vec!["plugin.a.*".into()], "now", tx));
    let marker = next(&mut rx).await;
    assert_eq!(marker.event_type, vynkor::events::bus::EVENT_CURSOR_TYPE);
    assert!(!marker.cursor.is_empty());

    bus.publish(typed("skip", "plugin.b.x"), &registry).await;
    bus.publish(typed("one", "plugin.a.x"), &registry).await;
    bus.publish(typed("two", "plugin.a.y"), &registry).await;
    let one = next(&mut rx).await;
    let two = next(&mut rx).await;
    assert_eq!(
        (one.event_id.as_str(), two.event_id.as_str()),
        ("one", "two")
    );
    assert!(!one.cursor.is_empty() && one.cursor != two.cursor);
    // the stream subscriber is not a fan-out subscriber: no second copy
    assert!(bus.subscribers("plugin.a.*").is_empty());
}

#[tokio::test]
async fn stream_resumes_after_cursor_and_replays_all_for_foreign_epoch() {
    let bus = store_bus("resume");
    let registry = make_registry();
    for id in ["e1", "e2", "e3"] {
        bus.publish(typed(id, "plugin.a.x"), &registry).await;
    }
    let (tx, mut rx) = mpsc::channel(16);
    bus.subscribe_stream("dev", vec!["plugin.a.x".into()], "now", tx);
    let start = next(&mut rx).await.cursor;
    bus.unsubscribe_all("dev");
    assert!(!bus.has_stream("dev"));

    // the cursor of e1 resumes at e2
    let (tx, mut rx) = mpsc::channel(16);
    let epoch = start.rsplit_once(':').unwrap().0.to_string();
    let head: u64 = start.rsplit_once(':').unwrap().1.parse().unwrap();
    let after_e1 = format!("{epoch}:{}", head - 2);
    bus.subscribe_stream("dev", vec!["plugin.a.x".into()], &after_e1, tx);
    assert_eq!(
        next(&mut rx).await.event_type,
        vynkor::events::bus::EVENT_CURSOR_TYPE
    );
    assert_eq!(next(&mut rx).await.event_id, "e2");
    assert_eq!(next(&mut rx).await.event_id, "e3");
    bus.unsubscribe_all("dev");

    // a cursor from another store replays everything stored
    let (tx, mut rx) = mpsc::channel(16);
    bus.subscribe_stream("dev", vec!["plugin.a.x".into()], "deadbeef:2", tx);
    next(&mut rx).await;
    for id in ["e1", "e2", "e3"] {
        assert_eq!(next(&mut rx).await.event_id, id);
    }
}

#[tokio::test]
async fn second_stream_subscribe_adds_patterns_and_unsubscribe_removes() {
    let bus = store_bus("patterns");
    let registry = make_registry();
    let (tx, mut rx) = mpsc::channel(16);
    bus.subscribe_stream("dev", vec!["plugin.a.x".into()], "now", tx.clone());
    next(&mut rx).await;
    bus.subscribe_stream("dev", vec!["plugin.b.x".into()], "ignored", tx);
    bus.publish(typed("b1", "plugin.b.x"), &registry).await;
    assert_eq!(next(&mut rx).await.event_id, "b1");
    bus.unsubscribe("dev", vec!["plugin.b.x".into()]);
    bus.publish(typed("b2", "plugin.b.x"), &registry).await;
    bus.publish(typed("a1", "plugin.a.x"), &registry).await;
    assert_eq!(next(&mut rx).await.event_id, "a1");
}

#[tokio::test]
async fn stream_without_store_is_refused() {
    let bus = EventBus::new();
    let (tx, _rx) = mpsc::channel(1);
    assert!(!bus.subscribe_stream("dev", vec!["plugin.a.x".into()], "now", tx));
}

#[tokio::test]
async fn publish_remote_drops_a_replayed_duplicate() {
    let bus = store_bus("remote_dup");
    let registry = make_registry();
    let mut rx = register_plugin(&registry, "sub", 1);
    bus.subscribe("sub", vec!["plugin.a.x".into()]);
    bus.publish_remote(typed("r1", "plugin.a.x"), &registry)
        .await;
    bus.publish_remote(typed("r1", "plugin.a.x"), &registry)
        .await;
    assert_eq!(
        decode_event_from_frame(rx.recv().await.unwrap()).event_id,
        "r1"
    );
    assert!(rx.try_recv().is_err(), "duplicate must not be delivered");
}

#[tokio::test]
async fn subscription_changes_bump_the_generation() {
    let bus = EventBus::new();
    let mut gen = bus.watch_subscriptions();
    gen.borrow_and_update();
    bus.subscribe("p", vec!["plugin.a.x".into()]);
    assert!(gen.has_changed().unwrap());
    assert_eq!(bus.subscribed_patterns(), vec!["plugin.a.x".to_string()]);
    gen.borrow_and_update();
    bus.unsubscribe_all("p");
    assert!(gen.has_changed().unwrap());
    assert!(bus.subscribed_patterns().is_empty());
}

// ── LOCAL_RUNTIME_ISSUES #3: unrouted events must not go dead ────────────────

fn shared_store(tag: &str) -> Arc<vynkor::events::store::EventStore> {
    use std::os::unix::fs::PermissionsExt;
    let dir =
        std::env::temp_dir().join(format!("vynkor_bus_unrouted_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    Arc::new(vynkor::events::store::EventStore::new(&dir).unwrap())
}

#[tokio::test]
async fn event_without_subscribers_is_not_left_pending() {
    let store = shared_store("none");
    let bus = EventBus::with_store(Arc::clone(&store));
    let registry = make_registry();

    bus.publish(typed("unrouted-1", "nobody.listens"), &registry)
        .await;
    // mark runs on a blocking task; give it a moment
    for _ in 0..50 {
        if store.pending_older_than(0).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pending: Vec<String> = store
        .pending_older_than(0)
        .into_iter()
        .map(|e| e.event_id)
        .collect();
    assert!(
        pending.is_empty(),
        "no-subscriber event stays pending and the retry worker drives it dead: {pending:?}"
    );
}

#[tokio::test]
async fn event_with_subscriber_stays_pending_until_ack() {
    let store = shared_store("routed");
    let bus = EventBus::with_store(Arc::clone(&store));
    let registry = make_registry();
    let _rx = register_plugin(&registry, "sub", 1);
    bus.subscribe("sub", vec!["somebody.listens".to_string()]);

    bus.publish(typed("routed-1", "somebody.listens"), &registry)
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let pending: Vec<String> = store
        .pending_older_than(0)
        .into_iter()
        .map(|e| e.event_id)
        .collect();
    assert_eq!(pending, vec!["routed-1".to_string()]);
}
