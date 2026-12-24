//! Why a plugin is not running: crashed, never started, or stopped by the
//! user; and a stop that outlives the kernel.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use vynkor::api::server::{create_router_full, RouterConfig};
use vynkor::events::bus::EventBus;
use vynkor::plugins::lazy::ManagerStarter;
use vynkor::plugins::loader::PluginLoader;
use vynkor::plugins::manager::PluginManager;
use vynkor::plugins::registry::PluginRegistry;
use vynkor::plugins::reload::{Reloader, SharedDefs};
use vynkor::plugins::supervisor::PluginSupervisor;
use vynkor::utils::config::PluginDef;

struct Kernel {
    manager: Arc<PluginManager>,
    bus: Arc<EventBus>,
    defs: SharedDefs,
    monitor: tokio::task::JoinHandle<()>,
}

impl Drop for Kernel {
    fn drop(&mut self) {
        self.monitor.abort();
    }
}

/// what the orchestrator wires up, over `data_dir`
async fn boot(data_dir: &Path, defs: Vec<PluginDef>) -> Kernel {
    let registry = Arc::new(PluginRegistry::new());
    let bus = Arc::new(EventBus::new());
    let supervisor = Arc::new(PluginSupervisor::with_events(
        "/tmp/vynkor_test_state.sock",
        50,
        Some(Arc::clone(&bus)),
        Some(Arc::clone(&registry)),
        20,
        200,
    ));
    let watched = Arc::clone(&supervisor);
    let monitor = tokio::spawn(async move { watched.monitor_loop().await });
    let manager = Arc::new(PluginManager::new(supervisor, registry).with_data_dir(data_dir));
    PluginLoader::load_all(&defs, &manager, Some(&bus), 300).await;
    Kernel {
        manager,
        bus,
        defs: defs.into(),
        monitor,
    }
}

impl Kernel {
    async fn call(&self, method: &str, uri: &str) -> (StatusCode, serde_json::Value) {
        let app = create_router_full(RouterConfig {
            manager: Arc::clone(&self.manager),
            device_store: None,
            pairing: None,
            jwt_validator: None,
            ws_router_tx: None,
            ws_disconnect_tx: None,
            started_at: std::time::Instant::now(),
            rate_limit_rps: None,
            rate_limit_burst: None,
            plugin_defs: self.defs.clone(),
            ws_handshake_timeout_secs: 5,
            max_ws_connections: 1024,
            ws_register_timeout_secs: 10,
            ws_device_recheck_secs: 10,
        })
        .app;
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or_default())
    }

    async fn row(&self, id: &str) -> serde_json::Value {
        let (_, rows) = self.call("GET", "/plugins").await;
        let rows = rows.as_array().unwrap();
        rows.iter().find(|r| r["plugin_id"] == id).unwrap().clone()
    }

    async fn wait_state(&self, id: &str, state: &str) -> serde_json::Value {
        for _ in 0..200 {
            let row = self.row(id).await;
            if row["state"] == state {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{id} never became {state}: {}", self.row(id).await);
    }
}

fn sh(id: &str, script: &str) -> PluginDef {
    PluginDef {
        id: id.into(),
        binary: "/bin/sh".into(),
        args: vec!["-c".into(), script.into()],
        restart: "never".into(),
        ..Default::default()
    }
}

fn sleeper(id: &str) -> PluginDef {
    sh(id, "exec sleep 60")
}

#[tokio::test]
async fn a_crashed_plugin_is_failed_with_its_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let k = boot(
        dir.path(),
        vec![sh("st-code", "echo out of memory; exit 3")],
    )
    .await;
    let row = k.wait_state("st-code", "failed").await;
    assert_eq!(row["failure"]["exit_code"], 3);
    assert_eq!(row["failure"]["message"], "exited with code 3");
    assert!(row["failure"]["at"].as_u64().unwrap() > 0);
    // and its log can still be read
    let (status, log) = k.call("GET", "/plugins/st-code/logs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(log.to_string().contains("out of memory"), "{log}");
}

#[tokio::test]
async fn a_killed_plugin_names_the_signal() {
    let dir = tempfile::tempdir().unwrap();
    let k = boot(dir.path(), vec![sh("st-sig", "kill -SEGV $$")]).await;
    let row = k.wait_state("st-sig", "failed").await;
    assert_eq!(row["failure"]["signal"], 11);
    assert_eq!(row["failure"]["message"], "killed by SIGSEGV");
}

#[tokio::test]
async fn a_plugin_that_ends_well_is_stopped_not_failed() {
    let dir = tempfile::tempdir().unwrap();
    let k = boot(dir.path(), vec![sh("st-done", "exit 0")]).await;
    let row = k.wait_state("st-done", "stopped").await;
    assert!(row.get("failure").is_none(), "{row}");
}

#[tokio::test]
async fn a_plugin_that_cannot_start_is_failed() {
    let dir = tempfile::tempdir().unwrap();
    let mut gone = sleeper("st-gone");
    gone.binary = "/nonexistent/plugin".into();
    let k = boot(dir.path(), vec![gone]).await;
    let row = k.row("st-gone").await;
    assert_eq!(row["state"], "failed");
    let why = row["failure"]["message"].as_str().unwrap();
    assert!(!why.is_empty());
}

#[tokio::test]
async fn a_refused_plugin_says_what_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("needy");
    std::fs::copy("/bin/sleep", &bin).unwrap();
    std::fs::write(
        dir.path().join("plugin.json"),
        r#"{"plugin_id":"st-needy","name":"st-needy","version":"1.0.0","binary":"needy","kernel_compatibility_range":{"min":"0.1.0","max":"9.0.0"},"permissions":[],"requires":["st-base"]}"#,
    )
    .unwrap();
    let mut def = sleeper("st-needy");
    def.binary = bin.to_str().unwrap().into();
    let k = boot(dir.path(), vec![def]).await;
    let row = k.row("st-needy").await;
    assert_eq!(row["state"], "failed", "{row}");
    let why = row["failure"]["message"].as_str().unwrap();
    assert!(why.contains("st-base"), "{why}");
}

#[tokio::test]
async fn a_plugin_that_has_not_registered_yet_is_starting() {
    let dir = tempfile::tempdir().unwrap();
    let k = boot(dir.path(), vec![sleeper("st-slow")]).await;
    let row = k.row("st-slow").await;
    assert_eq!(row["state"], "starting");
    assert!(row.get("failure").is_none(), "{row}");
    k.manager.stop("st-slow").await.unwrap();
}

/// it used to answer 404 between two crashes, so it could not be stopped
#[tokio::test]
async fn a_crash_looping_plugin_shows_why_and_can_be_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let mut def = sh("st-loop", "sleep 0.05; exit 7");
    def.restart = "on-failure".into();
    def.max_restarts = 1000;
    let k = boot(dir.path(), vec![def]).await;
    let mut row = serde_json::Value::Null;
    for _ in 0..200 {
        row = k.row("st-loop").await;
        if !row["failure"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(row["state"], "starting");
    assert_eq!(row["failure"]["exit_code"], 7);

    assert_eq!(
        k.call("POST", "/plugins/st-loop/stop").await.0,
        StatusCode::OK
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    let row = k.row("st-loop").await;
    assert_eq!(row["state"], "stopped");
    assert!(row.get("failure").is_none(), "{row}");
}

#[tokio::test]
async fn a_stop_is_kept_across_a_kernel_restart_until_started_again() {
    let dir = tempfile::tempdir().unwrap();
    let defs = vec![sleeper("st-off"), sleeper("st-on")];
    let k = boot(dir.path(), defs.clone()).await;
    assert_eq!(
        k.call("POST", "/plugins/st-off/stop").await.0,
        StatusCode::OK
    );
    assert_eq!(k.row("st-off").await["state"], "stopped");
    // the kernel going down is not a stop by the user
    k.manager.stop("st-on").await.unwrap();
    drop(k);

    let k = boot(dir.path(), defs.clone()).await;
    assert_eq!(k.row("st-off").await["state"], "stopped");
    assert!(!k.manager.is_supervised("st-off"));
    assert!(k.manager.is_supervised("st-on"));
    assert_eq!(
        k.call("POST", "/plugins/st-off/start").await.0,
        StatusCode::OK
    );
    k.manager.stop("st-off").await.unwrap();
    k.manager.stop("st-on").await.unwrap();
    drop(k);

    let k = boot(dir.path(), defs).await;
    assert!(
        k.manager.is_supervised("st-off"),
        "started again: it stays on"
    );
    k.manager.stop("st-off").await.unwrap();
    k.manager.stop("st-on").await.unwrap();
}

/// the loader subscribes a plugin when it spawns it; one it left stopped must
/// get its events when the user starts it
#[tokio::test]
async fn a_plugin_started_by_hand_gets_its_declared_events() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("listener");
    std::fs::copy("/bin/sleep", &bin).unwrap();
    std::fs::write(
        dir.path().join("plugin.json"),
        r#"{"plugin_id":"st-ear","name":"st-ear","version":"1.0.0","binary":"listener","kernel_compatibility_range":{"min":"0.1.0","max":"9.0.0"},"permissions":[],"events":["st.rang"]}"#,
    )
    .unwrap();
    let mut def = sleeper("st-ear");
    def.binary = bin.to_str().unwrap().into();
    def.args = vec!["60".into()];
    let k = boot(dir.path(), vec![def.clone()]).await;
    k.call("POST", "/plugins/st-ear/stop").await;
    drop(k);

    let k = boot(dir.path(), vec![def]).await;
    assert!(k.bus.subscribers("st.rang").is_empty());
    assert_eq!(
        k.call("POST", "/plugins/st-ear/start").await.0,
        StatusCode::OK
    );
    assert_eq!(k.bus.subscribers("st.rang"), ["st-ear"]);
    k.manager.stop("st-ear").await.unwrap();
}

#[tokio::test]
async fn a_reload_leaves_a_stopped_plugin_off_and_forgets_a_removed_one() {
    let dir = tempfile::tempdir().unwrap();
    let k = boot(dir.path(), vec![sleeper("st-rl")]).await;
    k.call("POST", "/plugins/st-rl/stop").await;
    let reloader = Reloader::new(
        Arc::clone(&k.manager),
        Arc::clone(&k.bus),
        k.defs.clone(),
        Arc::new(ManagerStarter::new(Arc::clone(&k.manager), HashMap::new())),
        300,
        None,
    );

    // an update changes the def; the user still wants it off
    reloader.apply(vec![sh("st-rl", "exec sleep 61")]).await;
    assert!(!k.manager.is_supervised("st-rl"));
    assert_eq!(k.row("st-rl").await["state"], "stopped");

    // removed and installed again: a fresh plugin
    reloader.apply(vec![]).await;
    reloader.apply(vec![sleeper("st-rl")]).await;
    assert!(k.manager.is_supervised("st-rl"));
    k.manager.stop("st-rl").await.unwrap();
}

#[tokio::test]
async fn an_unreadable_list_of_stopped_plugins_does_not_stop_the_kernel() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("stopped-plugins.json"), "{oops").unwrap();
    let k = boot(dir.path(), vec![sleeper("st-any")]).await;
    assert!(k.manager.is_supervised("st-any"));
    k.manager.stop("st-any").await.unwrap();
}
