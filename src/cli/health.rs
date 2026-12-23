//! Health column for `vyn status` (FOUNDATION FND-08).
//!
//! Convention: a plugin `foo-bar` answers `foo_bar_status` with a JSON
//! object. It is healthy unless the call fails or the object says otherwise:
//! `"ok": false` / `"healthy": false`, or a `checks` entry with
//! `"ok": false`. `vyn status` calls every running local plugin that
//! declares the action, in parallel with a short timeout, through the same
//! socket client as `vyn call`.

use std::collections::HashMap;
use std::path::Path;

use futures_util::future::join_all;
use serde_json::Value;

use crate::cli::call::{call, permissions_for, Outcome};
use crate::utils::config::Config;

/// Per-plugin wait for the status answer, ms.
pub const HEALTH_TIMEOUT_MS: u32 = 3_000;
const DETAIL_MAX: usize = 48;

/// `foo-bar` → `foo_bar_status`.
pub fn status_action_name(plugin_id: &str) -> String {
    format!("{}_status", plugin_id.replace('-', "_"))
}

/// The plugin's status action and the permission it declares for it, when
/// its configured manifest declares one.
pub fn status_action(cfg: &Config, plugin_id: &str) -> Option<(String, Option<String>)> {
    let def = cfg.plugins.iter().find(|d| d.id == plugin_id)?;
    let dir = Path::new(&def.binary).parent()?;
    let raw = std::fs::read_to_string(dir.join("plugin.json")).ok()?;
    let m: Value = serde_json::from_str(&raw).ok()?;
    let want = status_action_name(plugin_id);
    let spec = m["actions"]
        .as_array()?
        .iter()
        .find(|a| a.as_str().or_else(|| a["name"].as_str()) == Some(want.as_str()))?;
    let perm = spec["permission"]
        .as_str()
        .and_then(crate::auth::permissions::resolve_permission)
        .map(|p| p.as_str_name().to_string());
    Some((want, perm))
}

fn short(s: &str) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() <= DETAIL_MAX {
        s
    } else {
        format!("{}…", s.chars().take(DETAIL_MAX - 1).collect::<String>())
    }
}

/// One cell of the HEALTH column for what the status call returned.
pub fn summarize(outcome: &anyhow::Result<Outcome>) -> String {
    match outcome {
        Err(_) => "unreachable".to_string(),
        Ok(Outcome::Failed { status, error, .. }) => match status.as_str() {
            "ACTION_TIMEOUT" => "timeout".to_string(),
            "ACTION_ERROR" if !error.trim().is_empty() => format!("error: {}", short(error)),
            other => format!(
                "error: {}",
                other
                    .trim_start_matches("ACTION_")
                    .to_lowercase()
                    .replace('_', " ")
            ),
        },
        Ok(Outcome::Ok(data)) => {
            let v: Value = serde_json::from_str(data).unwrap_or(Value::Null);
            let failed_check = v["checks"].as_array().and_then(|cs| {
                cs.iter().find(|c| c["ok"] == Value::Bool(false)).map(|c| {
                    let name = c["name"].as_str().unwrap_or("check");
                    match c["detail"].as_str() {
                        Some(d) if !d.is_empty() => format!("{name}: {d}"),
                        _ => name.to_string(),
                    }
                })
            });
            let flagged = v["ok"] == Value::Bool(false) || v["healthy"] == Value::Bool(false);
            if !flagged && failed_check.is_none() {
                return "ok".to_string();
            }
            let detail = failed_check
                .or_else(|| v["error"].as_str().map(str::to_string))
                .or_else(|| v["last_error"].as_str().map(str::to_string))
                .unwrap_or_default();
            if detail.is_empty() {
                "degraded".to_string()
            } else {
                format!("degraded: {}", short(&detail))
            }
        }
    }
}

/// HEALTH cell per plugin id, for the running local plugins in `plugins`
/// (the kernel's `/plugins` list). Plugins without a status action get
/// "-"; lazy and stopped ones are not woken up and get nothing.
pub async fn collect(cfg: &Config, plugins: &[Value]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut calls = Vec::new();
    for p in plugins {
        let (Some(id), Some("registered")) = (p["plugin_id"].as_str(), p["state"].as_str()) else {
            continue;
        };
        if p["device_id"].as_str().is_some_and(|d| d != "local") {
            continue;
        }
        match status_action(cfg, id) {
            None => {
                out.insert(id.to_string(), "-".to_string());
            }
            Some((action, perm)) => {
                let perms = permissions_for(perm, &[]).unwrap_or_default();
                let id = id.to_string();
                calls.push(async move {
                    let r = call(
                        cfg,
                        &action,
                        "{}".to_string(),
                        HEALTH_TIMEOUT_MS,
                        perms,
                        Some(&id),
                    )
                    .await;
                    (id, summarize(&r))
                });
            }
        }
    }
    out.extend(join_all(calls).await);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(json: &str) -> anyhow::Result<Outcome> {
        Ok(Outcome::Ok(json.to_string()))
    }

    #[test]
    fn status_action_name_maps_dashes() {
        assert_eq!(status_action_name("telegram-bot"), "telegram_bot_status");
        assert_eq!(status_action_name("notes"), "notes_status");
    }

    #[test]
    fn summarize_reads_the_convention() {
        assert_eq!(summarize(&ok(r#"{"version":"0.1.0"}"#)), "ok");
        assert_eq!(summarize(&ok("null")), "ok");
        assert_eq!(summarize(&ok(r#"{"ok":false}"#)), "degraded");
        assert_eq!(
            summarize(&ok(r#"{"healthy":false,"last_error":"db locked"}"#)),
            "degraded: db locked"
        );
        assert_eq!(
            summarize(&ok(
                r#"{"ok":true,"checks":[{"name":"model","ok":true},{"name":"mic","ok":false,"detail":"no device"}]}"#
            )),
            "degraded: mic: no device"
        );
        let long = format!(r#"{{"ok":false,"error":"{}"}}"#, "x".repeat(100));
        let cell = summarize(&ok(&long));
        assert!(
            cell.chars().count() <= "degraded: ".len() + DETAIL_MAX,
            "{cell}"
        );
        assert!(cell.ends_with('…'));
    }

    #[test]
    fn summarize_failures() {
        let failed = |s: &str, e: &str| {
            Ok(Outcome::Failed {
                status: s.to_string(),
                error: e.to_string(),
                data: String::new(),
            })
        };
        assert_eq!(summarize(&failed("ACTION_TIMEOUT", "")), "timeout");
        assert_eq!(summarize(&failed("ACTION_ERROR", "")), "error: error");
        assert_eq!(
            summarize(&failed("ACTION_ERROR", "no model\nloaded")),
            "error: no model loaded"
        );
        assert_eq!(
            summarize(&failed("ACTION_PERMISSION_DENY", "")),
            "error: permission deny"
        );
        assert_eq!(summarize(&Err(anyhow::anyhow!("refused"))), "unreachable");
    }
}
