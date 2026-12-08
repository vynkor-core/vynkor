//! FND-10: a plugin on a `role: client` kernel subscribes to events that are
//! published on the host kernel; the bridge mirrors the subscription and,
//! after the client kernel restarts, the host replays what it missed.

use crate::helpers::{isolated_data_dir, start_kernel_with_config, test_config};
use std::time::Duration;
use tokio::time::timeout;
use vynkor::proto::vynkor::{envelope, Event, PluginManifest};
use vynkor::utils::config::{BridgeConfig, Config, Role};
use vynkor_sdk::VynkorClient;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn client_config(socket: &str, host_port: u16, data_dir: std::path::PathBuf) -> Config {
    Config {
        role: Role::Client,
        device_id: Some("laptop".into()),
        data_dir,
        bridge: Some(BridgeConfig {
            host_url: format!("http://127.0.0.1:{host_port}"),
            transports: vec![],
            token: None,
            secret: None,
            mirror: vec![],
            ca_cert_path: None,
            keepalive_secs: 15,
        }),
        ..test_config(socket, free_port())
    }
}

fn host_event(id: &str, n: u32) -> Event {
    Event {
        event_id: id.into(),
        event_type: "plugin.pub.tick".into(),
        payload_json: format!("{{\"n\":{n}}}").into_bytes(),
        ..Default::default()
    }
}

async fn subscriber(socket: &str) -> VynkorClient {
    let mut c = None;
    for _ in 0..50 {
        if let Ok(conn) = VynkorClient::connect(socket).await {
            c = Some(conn);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut c = c.expect("client kernel socket");
    c.register("sub", PluginManifest::default()).await.unwrap();
    c.subscribe(vec!["plugin.pub.*".into()]).await.unwrap();
    c
}

/// next Event's id, skipping other frames
async fn next_event_id(c: &mut VynkorClient) -> String {
    loop {
        let env = timeout(Duration::from_secs(5), c.recv())
            .await
            .expect("event timed out")
            .expect("recv failed");
        if let Some(envelope::Payload::Event(ev)) = env.payload {
            assert!(ev.cursor.is_empty(), "plugins never see the stream cursor");
            return ev.event_id;
        }
    }
}

/// wait until the host has a stream open for the device
async fn wait_stream(host_bus: &vynkor::events::bus::EventBus) {
    for _ in 0..250 {
        if host_bus.has_stream("laptop") {
            // let the stream's start marker settle before publishing
            tokio::time::sleep(Duration::from_millis(50)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("host never opened a stream for the device");
}

async fn wait_no_stream(host_bus: &vynkor::events::bus::EventBus) {
    // client shutdown waits out its grace window before dropping the bridge
    for _ in 0..1000 {
        if !host_bus.has_stream("laptop") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("host kept the stream of a disconnected device");
}

#[tokio::test(flavor = "multi_thread")]
async fn host_events_reach_client_plugins_and_replay_after_restart() {
    let host_port = free_port();
    let (host_stop, host_reg, host_bus) =
        start_kernel_with_config(test_config("/tmp/vynkor_fnd10_host.sock", host_port)).await;

    let client_data = isolated_data_dir();
    let (client_stop, _, _) = start_kernel_with_config(client_config(
        "/tmp/vynkor_fnd10_client_a.sock",
        host_port,
        client_data.clone(),
    ))
    .await;
    let mut sub = subscriber("/tmp/vynkor_fnd10_client_a.sock").await;
    wait_stream(&host_bus).await;

    // live: published on the host, delivered to the client kernel's plugin
    host_bus.publish(host_event("e1", 1), &host_reg).await;
    assert_eq!(next_event_id(&mut sub).await, "e1");

    // the client kernel goes away; the host keeps publishing
    drop(sub);
    let _ = client_stop.send(());
    wait_no_stream(&host_bus).await;
    host_bus.publish(host_event("e2", 2), &host_reg).await;
    host_bus.publish(host_event("e3", 3), &host_reg).await;

    // restart on the same data dir: the saved cursor resumes after e1
    let (client_stop, _, _) = start_kernel_with_config(client_config(
        "/tmp/vynkor_fnd10_client_b.sock",
        host_port,
        client_data,
    ))
    .await;
    let mut sub = subscriber("/tmp/vynkor_fnd10_client_b.sock").await;
    assert_eq!(next_event_id(&mut sub).await, "e2");
    assert_eq!(next_event_id(&mut sub).await, "e3");

    // and live again after the replay, with no duplicate of e1
    host_bus.publish(host_event("e4", 4), &host_reg).await;
    assert_eq!(next_event_id(&mut sub).await, "e4");

    let _ = client_stop.send(());
    let _ = host_stop.send(());
}

#[tokio::test(flavor = "multi_thread")]
async fn system_events_of_the_host_stay_on_the_host() {
    let host_port = free_port();
    let (host_stop, host_reg, host_bus) =
        start_kernel_with_config(test_config("/tmp/vynkor_fnd10_sys_host.sock", host_port)).await;
    let (client_stop, _, _) = start_kernel_with_config(client_config(
        "/tmp/vynkor_fnd10_sys_client.sock",
        host_port,
        isolated_data_dir(),
    ))
    .await;
    let mut sub = None;
    for _ in 0..50 {
        if let Ok(c) = VynkorClient::connect("/tmp/vynkor_fnd10_sys_client.sock").await {
            sub = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut sub = sub.unwrap();
    sub.register("sub", PluginManifest::default())
        .await
        .unwrap();
    sub.subscribe(vec!["*".into(), "system.*".into()])
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !host_bus.has_stream("laptop"),
        "`*` and `system.*` must not be mirrored to the host"
    );

    host_bus
        .publish(
            Event {
                event_id: "s1".into(),
                event_type: "system.plugin_joined".into(),
                payload_json: b"{}".to_vec(),
                ..Default::default()
            },
            &host_reg,
        )
        .await;
    let got = timeout(Duration::from_millis(500), async {
        loop {
            let env = sub.recv().await.unwrap();
            if let Some(envelope::Payload::Event(ev)) = env.payload {
                if ev.event_id == "s1" {
                    return;
                }
            }
        }
    })
    .await;
    assert!(
        got.is_err(),
        "host system event leaked to the client kernel"
    );

    let _ = client_stop.send(());
    let _ = host_stop.send(());
}
