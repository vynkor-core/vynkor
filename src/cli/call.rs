//! `vyn call` — invoke a plugin action through the running kernel
//! (FOUNDATION FND-03).
//!
//! Connects to the kernel socket as a short-lived client, the same way an
//! external plugin does, sends one `ActionRequest` to the `kernel` target and
//! prints the provider's `data_json`.
//!
//! Auth: with `jwt_secret` in the config the CLI acts as the operator who
//! owns that secret. It registers as `vyn-cli-<pid>` (`vyn-cli-<pid>-<n>`
//! for further calls from the same process, e.g. `vyn status` health
//! checks, so parallel calls do not collide), mints a token whose `sub` is that id and derives
//! the per-plugin frame-MAC key, exactly as `vyn token mint` /
//! `vyn token plugin-secret` would. The token carries only the permission
//! the action's provider declares for it in `plugin.json` (plus any
//! `--permission`), not a blanket grant. Without `jwt_secret` (a no-auth dev
//! kernel) it registers with the same permissions in its manifest.
//!
//! `--target PLUGIN` sets `ActionRequest.target_plugin` (protocol 1.9): the
//! call goes to exactly that plugin when several declare the action.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;
use vynkor_sdk::proto::{envelope, ActionRequest, ActionStatus, Envelope, PluginManifest};
use vynkor_sdk::VynkorClient;

use crate::utils::config::{load_config, Config};

/// Default wait for the response, ms.
pub const DEFAULT_TIMEOUT_MS: u32 = 30_000;

/// Params argument: inline JSON, `@path` to read a file, `-` for stdin.
pub fn read_params(raw: Option<&str>) -> anyhow::Result<String> {
    let text = match raw {
        None => "{}".to_string(),
        Some("-") => std::io::read_to_string(std::io::stdin())?,
        Some(s) => match s.strip_prefix('@') {
            Some(path) => std::fs::read_to_string(path)
                .map_err(|e| anyhow::anyhow!("params file {path}: {e}"))?,
            None => s.to_string(),
        },
    };
    serde_json::from_str::<Value>(&text)
        .map_err(|e| anyhow::anyhow!("params are not valid JSON: {e}"))?;
    Ok(text)
}

/// The permission the provider of `action` declares for it, in the
/// `PERMISSION_*` form, looked up in the configured plugins' manifests.
pub fn required_permission(cfg: &Config, action: &str) -> Option<String> {
    cfg.plugins.iter().find_map(|def| {
        let dir = Path::new(&def.binary).parent()?;
        let raw = std::fs::read_to_string(dir.join("plugin.json")).ok()?;
        let m: Value = serde_json::from_str(&raw).ok()?;
        let spec = m["actions"]
            .as_array()?
            .iter()
            .find(|a| a["name"].as_str() == Some(action))?;
        let perm = spec["permission"].as_str()?;
        crate::auth::permissions::resolve_permission(perm).map(|p| p.as_str_name().to_string())
    })
}

/// Permissions for the CLI's registration: the action's own requirement
/// plus `extra`, normalized and deduplicated.
pub fn permissions_for(required: Option<String>, extra: &[String]) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = required.into_iter().collect();
    for p in extra {
        let pt = crate::auth::permissions::resolve_permission(p)
            .ok_or_else(|| anyhow::anyhow!("unknown permission {p}"))?;
        out.push(pt.as_str_name().to_string());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// What one call came back with.
#[derive(Debug)]
pub enum Outcome {
    Ok(String),
    Failed {
        status: String,
        error: String,
        data: String,
    },
}

pub async fn call(
    cfg: &Config,
    action: &str,
    params: String,
    timeout_ms: u32,
    permissions: Vec<String>,
    target: Option<&str>,
) -> anyhow::Result<Outcome> {
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let client_id = match n {
        0 => format!("vyn-cli-{}", std::process::id()),
        n => format!("vyn-cli-{}-{n}", std::process::id()),
    };
    let socket = cfg.socket_path.as_str();
    let (mut client, token) = match &cfg.jwt_secret {
        Some(master) => {
            let audience = cfg
                .jwt_audience
                .clone()
                .unwrap_or_else(|| "vynkor".to_string());
            let token = crate::auth::jwt::mint_device_token(
                master.as_bytes(),
                &client_id,
                permissions.clone(),
                Vec::new(),
                // covers the call plus the connect; the token dies with it
                u64::from(timeout_ms / 1000) + 60,
                &audience,
            )
            .map_err(anyhow::Error::msg)?;
            let key = crate::auth::plugin_key::plugin_mac_secret(master.as_bytes(), &client_id);
            let client = VynkorClient::connect_with_secret(socket, key.as_bytes())
                .await
                .map_err(|e| {
                    anyhow::anyhow!("connect to {socket}: {e} (is the kernel running?)")
                })?;
            (client, token)
        }
        None => {
            let client = VynkorClient::connect(socket).await.map_err(|e| {
                anyhow::anyhow!("connect to {socket}: {e} (is the kernel running?)")
            })?;
            (client, String::new())
        }
    };
    let manifest = PluginManifest {
        permissions,
        ..Default::default()
    };
    let ack = client
        .register_full(&client_id, env!("CARGO_PKG_VERSION"), manifest, &token)
        .await
        .map_err(|e| anyhow::anyhow!("register: {e}"))?;
    if !ack.accepted {
        anyhow::bail!("the kernel refused the CLI client: {}", ack.reject_reason);
    }

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let action_id = format!("{client_id}-{nanos}");
    client
        .send(
            "kernel",
            Envelope {
                payload: Some(envelope::Payload::ActionRequest(ActionRequest {
                    action_id: action_id.clone(),
                    action: action.to_string(),
                    params_json: params.into_bytes(),
                    timeout_ms,
                    target_plugin: target.unwrap_or_default().to_string(),
                    ..Default::default()
                })),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| anyhow::anyhow!("send: {e}"))?;

    // a little past the kernel's own timeout, so its ACTION_TIMEOUT wins
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms) + 2_000);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            anyhow::bail!("no response within {timeout_ms} ms");
        }
        let env = client
            .recv_timeout(left)
            .await
            .map_err(|e| anyhow::anyhow!("waiting for the response: {e}"))?;
        match env.payload {
            Some(envelope::Payload::ActionResponse(r)) if r.action_id == action_id => {
                let data = String::from_utf8_lossy(&r.data_json).into_owned();
                return Ok(if r.status == ActionStatus::ActionOk as i32 {
                    Outcome::Ok(data)
                } else {
                    let status = ActionStatus::try_from(r.status)
                        .map(|s| s.as_str_name().to_string())
                        .unwrap_or_else(|_| r.status.to_string());
                    Outcome::Failed {
                        status,
                        error: r.error,
                        data,
                    }
                });
            }
            // refusals before routing come back as a bare Error envelope
            Some(envelope::Payload::Error(e)) => {
                anyhow::bail!("kernel error: {} {}", e.code, e.message);
            }
            _ => continue,
        }
    }
}

/// `vyn call` entry point. Exit 0 with `data_json` on stdout when the
/// action succeeded; exit 1 with the status and error on stderr otherwise.
pub async fn handle(
    config_path: &str,
    action: &str,
    params: Option<&str>,
    timeout_ms: u32,
    extra_permissions: &[String],
    target: Option<&str>,
) -> anyhow::Result<()> {
    let cfg = load_config(config_path)?;
    let params = read_params(params)?;
    let perms = permissions_for(required_permission(&cfg, action), extra_permissions)?;
    match call(&cfg, action, params, timeout_ms, perms, target).await? {
        Outcome::Ok(data) => {
            println!("{data}");
            Ok(())
        }
        Outcome::Failed {
            status,
            error,
            data,
        } => {
            eprintln!("{action}: {status}: {error}");
            if !data.is_empty() && data != "null" {
                println!("{data}");
            }
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params_default_inline_and_file() {
        assert_eq!(read_params(None).unwrap(), "{}");
        assert_eq!(read_params(Some(r#"{"a":1}"#)).unwrap(), r#"{"a":1}"#);
        assert!(read_params(Some("{not json")).is_err());
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("p.json");
        std::fs::write(&p, r#"{"text":"hi"}"#).unwrap();
        let arg = format!("@{}", p.display());
        assert_eq!(read_params(Some(&arg)).unwrap(), r#"{"text":"hi"}"#);
        assert!(read_params(Some("@/nonexistent/p.json")).is_err());
    }

    #[test]
    fn permission_comes_from_the_providers_manifest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("plugin.json"),
            serde_json::json!({"actions": [
                {"name": "db_get", "permission": "storage"},
                {"name": "db_ping"}
            ]})
            .to_string(),
        )
        .unwrap();
        let bin = dir.path().join("database");
        let cfg = Config {
            plugins: vec![serde_yaml::from_str(&format!(
                "id: database\nbinary: {}\n",
                bin.display()
            ))
            .unwrap()],
            ..Default::default()
        };
        assert_eq!(
            required_permission(&cfg, "db_get").as_deref(),
            Some("PERMISSION_STORAGE")
        );
        assert_eq!(required_permission(&cfg, "db_ping"), None);
        assert_eq!(required_permission(&cfg, "nope"), None);
    }

    #[test]
    fn permissions_are_normalized_and_deduplicated() {
        let p = permissions_for(
            Some("PERMISSION_STORAGE".into()),
            &["storage".into(), "network".into()],
        )
        .unwrap();
        assert_eq!(p, ["PERMISSION_NETWORK", "PERMISSION_STORAGE"]);
        assert!(permissions_for(None, &["nonsense".into()]).is_err());
    }
}
