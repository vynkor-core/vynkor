//! `vyn doctor` — preflight check of a kernel config and its plugins
//! (PLANS INF-08). Reads only local files; the kernel need not be running.
//!
//! Each check yields [`Finding`]s; any `Fail` makes the command exit 1.
//! What is checked:
//! - the config parses (with `plugins.d` merged) and the pid file is not stale;
//! - the socket directory exists and is writable;
//! - per plugin: the binary exists and is executable; its `plugin.json`
//!   passes the same validation the loader runs before spawning (kernel
//!   compatibility, permissions); `config_schema.required` env keys are set;
//! - `requires` (hard) and `uses` (optional) dependencies that are not
//!   configured;
//! - action names declared by more than one plugin (the router refuses to
//!   route those, so every call fails with ACTION_NOT_FOUND);
//! - sandboxed plugins: user namespaces are available;
//! - keys the config or a drop-in sets that the kernel does not know
//!   (typos are otherwise ignored silently), with the closest known key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::utils::config::{Config, PluginDef};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub level: Level,
    /// `config`, `kernel`, `sandbox` or a plugin id.
    pub subject: String,
    pub message: String,
}

fn f(level: Level, subject: &str, message: impl Into<String>) -> Finding {
    Finding {
        level,
        subject: subject.to_string(),
        message: message.into(),
    }
}

/// The plugin's `plugin.json`, next to its binary.
fn manifest_of(def: &PluginDef) -> Option<(PathBuf, Value)> {
    let path = Path::new(&def.binary).parent()?.join("plugin.json");
    let raw = std::fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok().map(|v| (path, v))
}

/// `KEY` of every `KEY=VALUE` entry in a plugin's `env:` list.
fn env_keys(def: &PluginDef) -> Vec<&str> {
    def.env
        .iter()
        .filter_map(|e| e.split_once('=').map(|(k, _)| k.trim()))
        .collect()
}

pub fn check_plugin(def: &PluginDef) -> Vec<Finding> {
    let id = def.id.as_str();
    let mut out = Vec::new();
    let bin = Path::new(&def.binary);
    match std::fs::metadata(bin) {
        Err(e) => out.push(f(Level::Fail, id, format!("binary {}: {e}", def.binary))),
        Ok(m) => {
            use std::os::unix::fs::PermissionsExt;
            if !m.is_file() || m.permissions().mode() & 0o111 == 0 {
                out.push(f(
                    Level::Fail,
                    id,
                    format!("binary {} is not an executable file", def.binary),
                ));
            }
        }
    }
    match crate::plugins::loader::validate_plugin_def(def) {
        Err(e) => out.push(f(Level::Fail, id, format!("plugin.json rejected: {e}"))),
        Ok(None) => out.push(f(
            Level::Warn,
            id,
            "no plugin.json next to the binary: no action docs, no compatibility check",
        )),
        Ok(Some(_)) => {}
    }
    if let Some((_, m)) = manifest_of(def) {
        let have = env_keys(def);
        let missing: Vec<&str> = m["config_schema"]["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|k| !have.contains(k) && std::env::var_os(k).is_none())
            .collect();
        if !missing.is_empty() {
            out.push(f(
                Level::Warn,
                id,
                format!(
                    "required setting(s) not in env: {} (fine if the plugin reads them from the vault)",
                    missing.join(", ")
                ),
            ));
        }
    }
    if out.is_empty() {
        out.push(f(Level::Ok, id, "binary and plugin.json ok"));
    }
    out
}

/// Actions declared by more than one plugin: `action → [plugin ids]`.
pub fn action_collisions(manifests: &[(String, Value)]) -> BTreeMap<String, Vec<String>> {
    let mut by_action: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (id, m) in manifests {
        for a in m["actions"].as_array().into_iter().flatten() {
            let name = a.as_str().or_else(|| a["name"].as_str());
            if let Some(name) = name {
                by_action
                    .entry(name.to_string())
                    .or_default()
                    .push(id.clone());
            }
        }
    }
    by_action.retain(|_, ids| ids.len() > 1);
    by_action
}

/// FND-01: `providers:` / `action_providers:` must name a known interface and
/// a configured plugin that declares what it is chosen for.
pub fn provider_findings(
    cfg: &Config,
    manifests: &[(String, Value)],
    unknown: &[String],
) -> Vec<Finding> {
    let mut out = Vec::new();
    for iface in unknown {
        out.push(f(
            Level::Fail,
            "config",
            format!("providers: names unknown interface {iface}"),
        ));
    }
    let declares = |plugin: &str, action: &str| {
        manifests.iter().any(|(id, m)| {
            id == plugin
                && m["actions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|a| a.as_str().or_else(|| a["name"].as_str()) == Some(action))
        })
    };
    let configured = |plugin: &str| cfg.plugins.iter().any(|p| p.id == plugin);
    let mut chosen: Vec<(String, String, Vec<String>)> = Vec::new();
    for (iface, plugin) in &cfg.providers {
        let actions: Vec<String> = vynkor_wire::interfaces::catalog()
            .iter()
            .filter(|i| &i.name == iface)
            .flat_map(|i| i.actions.clone())
            .collect();
        if !actions.is_empty() {
            chosen.push((format!("providers: {iface}"), plugin.clone(), actions));
        }
    }
    for (action, plugin) in &cfg.action_providers {
        chosen.push((
            format!("action_providers: {action}"),
            plugin.clone(),
            vec![action.clone()],
        ));
    }
    chosen.sort();
    for (what, plugin, actions) in chosen {
        if !configured(&plugin) {
            out.push(f(
                Level::Fail,
                "config",
                format!("{what} → {plugin}, but {plugin} is not configured: those actions fail"),
            ));
            continue;
        }
        let missing: Vec<&str> = actions
            .iter()
            .map(String::as_str)
            .filter(|a| !declares(&plugin, a))
            .collect();
        if !missing.is_empty() {
            out.push(f(
                Level::Fail,
                "config",
                format!(
                    "{what} → {plugin}, but {plugin} does not declare {}",
                    missing.join(", ")
                ),
            ));
        }
    }
    out
}

/// Declared dependencies that are not configured. `requires` (hard): the
/// loader refuses the dependent plugin, so that is a failure. `uses`
/// (optional): the plugin runs with a feature off, so that is a warning.
/// A `uses` entry may name an interface (`tts@1`): any configured plugin
/// whose manifest `implements` it satisfies it (`tts` or `speech`).
pub fn dependency_findings(manifests: &[(String, Value)]) -> Vec<Finding> {
    use vynkor_wire::interfaces::lookup;
    let configured: std::collections::BTreeSet<&str> =
        manifests.iter().map(|(id, _)| id.as_str()).collect();
    let strs = |m: &Value, key: &str| -> Vec<String> {
        m[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let implemented = |iface: &str, by_other_than: &str| {
        let want = lookup(iface);
        manifests.iter().any(|(id, m)| {
            id != by_other_than
                && want.is_some()
                && strs(m, "implements").iter().any(|r| lookup(r) == want)
        })
    };
    let mut out = Vec::new();
    for (id, m) in manifests {
        let (iface_reqs, hard): (Vec<String>, Vec<String>) = strs(m, "requires")
            .into_iter()
            .filter(|d| !configured.contains(d.as_str()))
            .partition(|d| d.contains('@'));
        if !iface_reqs.is_empty() {
            out.push(f(
                Level::Fail,
                id,
                format!(
                    "requires {}: requires names plugins only (the kernel starts them first); \
                     put interfaces in uses",
                    iface_reqs.join(", ")
                ),
            ));
        }
        if !hard.is_empty() {
            out.push(f(
                Level::Fail,
                id,
                format!(
                    "requires {} but it is not configured: the kernel will refuse to load {id}",
                    hard.join(", ")
                ),
            ));
        }
        let mut soft = Vec::new();
        for dep in strs(m, "uses") {
            if !dep.contains('@') {
                if !configured.contains(dep.as_str()) {
                    soft.push(dep);
                }
            } else if lookup(&dep).is_none() {
                out.push(f(
                    Level::Warn,
                    id,
                    format!("uses unknown interface {dep} (newer plugin than this kernel?)"),
                ));
            } else if !implemented(&dep, id) {
                soft.push(format!("{dep} (no configured plugin implements it)"));
            }
        }
        if !soft.is_empty() {
            out.push(f(
                Level::Warn,
                id,
                format!(
                    "optional dependenc(ies) not configured: {} (the features that need them are off)",
                    soft.join(", ")
                ),
            ));
        }
    }
    out
}

/// vynm's ledger (`installed.json`), resolved the way vynm does:
/// `$VYNM_STATE_DIR`, else `$XDG_DATA_HOME/vyn`, else `~/.local/share/vyn`.
pub fn vynm_ledger_path() -> std::path::PathBuf {
    let dir = std::env::var_os("VYNM_STATE_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(|d| Path::new(&d).join("vyn")))
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/share/vyn")))
        .unwrap_or_default();
    dir.join("installed.json")
}

/// vynm's plugin dir: `$VYNM_PLUGIN_DIR`, else `~/.local/lib/vyn/plugins`.
pub fn vynm_plugin_dir() -> std::path::PathBuf {
    std::env::var_os("VYNM_PLUGIN_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/lib/vyn/plugins")))
        .unwrap_or_default()
}

/// FND-05: a configured plugin whose binary sits in vynm's plugin dir but
/// that the ledger does not list was put there by hand: `vynm verify` and
/// `update` cannot see it. Plugins run from elsewhere (dev builds, test
/// kernels) and machines without a ledger are not reported.
pub fn ledger_findings(cfg: &Config, ledger: &Path, plugin_dir: &Path) -> Vec<Finding> {
    let Ok(raw) = std::fs::read_to_string(ledger) else {
        return Vec::new();
    };
    let Ok(state) = serde_json::from_str::<Value>(&raw) else {
        return vec![f(
            Level::Warn,
            "vynm",
            format!("{} is not valid JSON", ledger.display()),
        )];
    };
    let listed: std::collections::BTreeSet<&str> = state["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["slug"].as_str())
        .collect();
    let mut out = Vec::new();
    for def in &cfg.plugins {
        let Ok(rel) = Path::new(&def.binary).strip_prefix(plugin_dir) else {
            continue;
        };
        let Some(slug) = rel.components().next().and_then(|c| c.as_os_str().to_str()) else {
            continue;
        };
        if !listed.contains(slug) {
            out.push(f(
                Level::Warn,
                &def.id,
                format!(
                    "installed by hand in {}: vynm does not track it; `vynm adopt {slug}` lets verify/update see it",
                    plugin_dir.join(slug).display()
                ),
            ));
        }
    }
    out
}

/// Can this host create user namespaces (needed by `sandbox: true`)?
/// `None` when it can't be told from /proc.
pub fn userns_available(root: &Path) -> Option<bool> {
    let read = |p: &str| {
        std::fs::read_to_string(root.join(p))
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
    };
    let max = read("proc/sys/user/max_user_namespaces");
    let clone = read("proc/sys/kernel/unprivileged_userns_clone");
    match (max, clone) {
        (None, None) => None,
        (max, clone) => Some(max.unwrap_or(1) > 0 && clone.unwrap_or(1) == 1),
    }
}

/// Ubuntu 23.10 and newer let any program make a user namespace and then refuse it
/// everything inside, unless an AppArmor profile names the program. Returns the command
/// that adds one for `exe` when this process is held back that way.
pub fn apparmor_block(root: &Path, exe: &Path) -> Option<String> {
    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap_or_default();
    if read("proc/sys/kernel/apparmor_restrict_unprivileged_userns").trim() != "1"
        || read("proc/self/attr/current").trim() != "unconfined"
    {
        return None;
    }
    Some(format!(
        "printf 'abi <abi/4.0>,\\ninclude <tunables/global>\\nprofile vynkor-vyn \"{}\" flags=(unconfined) {{\\n  userns,\\n}}\\n' | sudo tee /etc/apparmor.d/vynkor-vyn >/dev/null && sudo apparmor_parser -r /etc/apparmor.d/vynkor-vyn",
        exe.display()
    ))
}

/// Sandboxed plugins that open their own connections and have no network to open them on:
/// the network permission, no `network` plugin to ask, and no `sandbox_network: true`.
/// `vynm` before 0.1.7 left every networked plugin like this.
fn cut_off_plugins(defs: &[PluginDef]) -> Vec<String> {
    use crate::plugins::loader::{declares_network, read_raw_manifest};
    defs.iter()
        .filter(|d| d.sandbox && !d.sandbox_network)
        .filter(|d| {
            read_raw_manifest(d).is_some_and(|m| {
                let asks_network = ["requires", "uses"].iter().any(|key| {
                    m[*key].as_array().is_some_and(|l| {
                        l.iter()
                            .filter_map(|v| v.as_str())
                            .any(|v| v.split('@').next() == Some("network"))
                    })
                });
                declares_network(&m) && !asks_network
            })
        })
        .map(|d| d.id.clone())
        .collect()
}

pub fn check_config(cfg: &Config) -> Vec<Finding> {
    let mut out = vec![f(
        Level::Ok,
        "config",
        format!("{} plugin(s) defined", cfg.plugins.len()),
    )];
    if let Some(dir) = Path::new(&cfg.socket_path).parent() {
        match std::fs::metadata(dir) {
            Ok(m) if m.is_dir() && !m.permissions().readonly() => {}
            Ok(_) => out.push(f(
                Level::Fail,
                "kernel",
                format!("socket dir {} is not writable", dir.display()),
            )),
            Err(e) => out.push(f(
                Level::Fail,
                "kernel",
                format!("socket dir {}: {e}", dir.display()),
            )),
        }
    }
    if let Ok(pid) = std::fs::read_to_string(&cfg.pid_file) {
        if let Ok(pid) = pid.lines().next().unwrap_or("").trim().parse::<u32>() {
            let gone = i32::try_from(pid)
                .ok()
                .filter(|pid| *pid > 0)
                .is_none_or(|pid| {
                    matches!(
                        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                        Err(nix::errno::Errno::ESRCH)
                    )
                });
            if gone {
                out.push(f(
                    Level::Warn,
                    "kernel",
                    format!(
                        "stale pid file {} (PID {pid} is gone)",
                        cfg.pid_file.display()
                    ),
                ));
            }
        }
    }
    let mut manifests = Vec::new();
    for def in &cfg.plugins {
        out.extend(check_plugin(def));
        if let Some((_, m)) = manifest_of(def) {
            manifests.push((def.id.clone(), m));
        }
    }
    out.extend(dependency_findings(&manifests));
    let (prefs, unknown) = crate::utils::config::action_preferences(cfg);
    out.extend(provider_findings(cfg, &manifests, &unknown));
    for (action, ids) in action_collisions(&manifests) {
        if prefs.get(&action).is_some_and(|p| ids.contains(p)) {
            continue; // the operator chose; provider_findings checked the choice
        }
        let hint = match vynkor_wire::interfaces::interfaces_of(&action).next() {
            Some(iface) => format!("add `providers: {{{iface}: {}}}` to the config", ids[0]),
            None => format!(
                "add `action_providers: {{{action}: {}}}` to the config",
                ids[0]
            ),
        };
        out.push(f(
            Level::Fail,
            "config",
            format!(
                "action {action} is declared by {}: the kernel routes it to nobody; {hint} (or run only one of them)",
                ids.join(" and ")
            ),
        ));
    }
    out.extend(ledger_findings(
        cfg,
        &vynm_ledger_path(),
        &vynm_plugin_dir(),
    ));
    if cfg.plugins.iter().any(|p| p.sandbox) && userns_available(Path::new("/")) == Some(false) {
        out.push(f(
            Level::Fail,
            "sandbox",
            "a plugin has sandbox: true but this host does not allow unprivileged user namespaces",
        ));
    }
    if cfg.plugins.iter().any(|p| p.sandbox) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("vyn"));
        if let Some(fix) = apparmor_block(Path::new("/"), &exe) {
            out.push(f(
                Level::Fail,
                "sandbox",
                format!(
                    "AppArmor on this system keeps vyn from sandboxing plugins, so none of them starts. Run once, then `vyn restart`:\n    {fix}"
                ),
            ));
        }
        for id in cut_off_plugins(&cfg.plugins) {
            out.push(f(
                Level::Fail,
                &id,
                format!(
                    "it connects to the internet itself and its sandbox has no network: add `sandbox_network: true` to plugins.d/{id}.yaml"
                ),
            ));
        }
    }
    out
}

/// FND-09: one warning per key serde skipped while loading.
pub fn unknown_key_findings(config_path: &str) -> Vec<Finding> {
    crate::utils::config_keys::unknown_keys(config_path)
        .into_iter()
        .map(|u| {
            let hint = u
                .suggestion
                .map(|k| format!(" (did you mean `{k}`?)"))
                .unwrap_or_default();
            f(
                Level::Warn,
                "config",
                format!(
                    "{}: unknown key `{}` is ignored{hint}",
                    u.file.display(),
                    u.path
                ),
            )
        })
        .collect()
}

fn render(findings: &[Finding]) -> String {
    let width = findings.iter().map(|f| f.subject.len()).max().unwrap_or(0);
    findings
        .iter()
        .map(|x| {
            let tag = match x.level {
                Level::Ok => " ok ",
                Level::Warn => "warn",
                Level::Fail => "FAIL",
            };
            format!("[{tag}] {:<width$}  {}\n", x.subject, x.message)
        })
        .collect()
}

pub fn handle(config_path: &str) -> anyhow::Result<()> {
    let cfg = match crate::utils::config::load_config(config_path) {
        Ok(c) => c,
        Err(e) => {
            print!(
                "{}",
                render(&[f(Level::Fail, "config", format!("{config_path}: {e}"))])
            );
            std::process::exit(1);
        }
    };
    let mut findings = check_config(&cfg);
    findings.extend(unknown_key_findings(config_path));
    print!("{}", render(&findings));
    let fails = findings.iter().filter(|x| x.level == Level::Fail).count();
    let warns = findings.iter().filter(|x| x.level == Level::Warn).count();
    println!("{fails} problem(s), {warns} warning(s)");
    if fails > 0 {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn def(id: &str, binary: &str) -> PluginDef {
        serde_yaml::from_str(&format!("id: {id}\nbinary: {binary}\n")).unwrap()
    }

    #[test]
    fn collisions_list_every_declarer() {
        let ms = vec![
            (
                "stt".to_string(),
                json!({"actions": [{"name": "stt_transcribe"}, {"name": "stt_models"}]}),
            ),
            (
                "speech".to_string(),
                json!({"actions": [{"name": "stt_transcribe"}, {"name": "tts_speak"}]}),
            ),
            ("old".to_string(), json!({"actions": ["stt_transcribe"]})),
        ];
        let c = action_collisions(&ms);
        assert_eq!(c.len(), 1);
        assert_eq!(c["stt_transcribe"], ["stt", "speech", "old"]);
    }

    #[test]
    fn missing_binary_fails_and_required_env_warns() {
        let dir = tempfile::tempdir().unwrap();
        let out = check_plugin(&def("ghost", dir.path().join("nope").to_str().unwrap()));
        assert!(out
            .iter()
            .any(|x| x.level == Level::Fail && x.message.contains("binary")));

        let bin = dir.path().join("p");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            dir.path().join("plugin.json"),
            json!({
                "plugin_id": "p", "version": "0.1.0", "binary": "p", "permissions": [],
                "kernel_compatibility_range": {"min": "0.0.1", "max": "*"},
                "actions": [],
                "config_schema": {"required": ["P_PLUGIN_TOKEN_X", "P_PLUGIN_SET"]}
            })
            .to_string(),
        )
        .unwrap();
        let mut d = def("p", bin.to_str().unwrap());
        d.env = vec!["P_PLUGIN_SET=1".into()];
        let out = check_plugin(&d);
        let warn = out
            .iter()
            .find(|x| x.level == Level::Warn)
            .expect("warning");
        assert!(
            warn.message.contains("P_PLUGIN_TOKEN_X") && !warn.message.contains("P_PLUGIN_SET"),
            "{out:?}"
        );
        assert!(!out.iter().any(|x| x.level == Level::Fail), "{out:?}");

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(check_plugin(&d)
            .iter()
            .any(|x| x.level == Level::Fail && x.message.contains("executable")));
    }

    #[test]
    fn incompatible_manifest_fails() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("p");
        std::fs::write(&bin, "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            dir.path().join("plugin.json"),
            json!({"plugin_id": "p", "version": "0.1.0", "binary": "p", "permissions": [],
                   "kernel_compatibility_range": {"min": "99.0.0", "max": "*"}, "actions": []})
            .to_string(),
        )
        .unwrap();
        let out = check_plugin(&def("p", bin.to_str().unwrap()));
        assert!(
            out.iter()
                .any(|x| x.level == Level::Fail && x.message.contains("plugin.json")),
            "{out:?}"
        );
    }

    #[test]
    fn userns_probe_reads_proc() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(userns_available(root.path()), None);
        std::fs::create_dir_all(root.path().join("proc/sys/user")).unwrap();
        std::fs::create_dir_all(root.path().join("proc/sys/kernel")).unwrap();
        std::fs::write(
            root.path().join("proc/sys/user/max_user_namespaces"),
            "1000\n",
        )
        .unwrap();
        assert_eq!(userns_available(root.path()), Some(true));
        std::fs::write(
            root.path()
                .join("proc/sys/kernel/unprivileged_userns_clone"),
            "0\n",
        )
        .unwrap();
        assert_eq!(userns_available(root.path()), Some(false));
    }

    /// Ubuntu 23.10 and newer: a namespace can be made and is useless without a profile.
    #[test]
    fn apparmor_that_blocks_the_sandbox_is_named_with_the_command_that_fixes_it() {
        let root = tempfile::tempdir().unwrap();
        let put = |p: &str, v: &str| {
            let p = root.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, v).unwrap();
        };
        let exe = Path::new("/home/u/.local/bin/vyn");
        put("proc/self/attr/current", "unconfined\n");
        assert_eq!(
            apparmor_block(root.path(), exe),
            None,
            "no such setting here"
        );
        put(
            "proc/sys/kernel/apparmor_restrict_unprivileged_userns",
            "0\n",
        );
        assert_eq!(apparmor_block(root.path(), exe), None, "switched off");
        put(
            "proc/sys/kernel/apparmor_restrict_unprivileged_userns",
            "1\n",
        );
        let fix = apparmor_block(root.path(), exe).expect("blocked");
        assert!(
            fix.contains("profile vynkor-vyn \"/home/u/.local/bin/vyn\""),
            "{fix}"
        );
        assert!(fix.contains("sudo apparmor_parser -r /etc/apparmor.d/vynkor-vyn"));
        // with the profile loaded the process runs under its name
        put("proc/self/attr/current", "vynkor-vyn (unconfined)\n");
        assert_eq!(apparmor_block(root.path(), exe), None);
    }

    #[test]
    fn a_networked_plugin_in_an_empty_network_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = |id: &str, manifest: &str, network: bool| {
            let d = dir.path().join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("plugin.json"), manifest).unwrap();
            let mut p = def(id, d.join("bin").to_str().unwrap());
            p.sandbox = true;
            p.sandbox_network = network;
            p
        };
        let m = |extra: &str| {
            format!(
                r#"{{"plugin_id":"x","version":"0.1.0","permissions":["network"],"binary":"bin","kernel_compatibility_range":{{"min":"0.1.0","max":"*"}},"files":["bin","plugin.json"]{extra}}}"#
            )
        };
        let found = cut_off_plugins(&[
            plugin("network", &m(""), false),
            plugin("mqtt", &m(""), true),
            plugin("weather", &m(r#","requires":["network"]"#), false),
        ]);
        assert_eq!(found, vec!["network".to_string()]);
    }

    #[test]
    fn missing_requires_fail_and_missing_uses_warn() {
        let ms = vec![
            (
                "notes".to_string(),
                json!({"requires": ["database"], "uses": ["secrets"], "actions": []}),
            ),
            ("database".to_string(), json!({"actions": []})),
            (
                "rss".to_string(),
                json!({"requires": ["database", "network"], "actions": []}),
            ),
        ];
        let out = dependency_findings(&ms);
        assert_eq!(out.len(), 2, "{out:?}");
        assert!(out.iter().any(|x| x.level == Level::Warn
            && x.subject == "notes"
            && x.message.contains("secrets")));
        assert!(out.iter().any(|x| x.level == Level::Fail
            && x.subject == "rss"
            && x.message.contains("network")
            && !x.message.contains("database")));
    }
    #[test]
    fn hand_placed_plugins_outside_the_ledger_warn() {
        let dir = tempfile::tempdir().unwrap();
        let plugins = dir.path().join("plugins");
        let ledger = dir.path().join("installed.json");
        let mut cfg = Config::default();
        for (id, bin) in [
            ("notes", plugins.join("notes/notes")),
            ("speech", plugins.join("speech/speech")),
            ("dev", dir.path().join("build/dev")),
        ] {
            cfg.plugins.push(PluginDef {
                id: id.into(),
                binary: bin.display().to_string(),
                ..Default::default()
            });
        }
        assert!(
            ledger_findings(&cfg, &ledger, &plugins).is_empty(),
            "no ledger, no report"
        );
        std::fs::write(
            &ledger,
            r#"{"schema_version":3,"entries":[{"slug":"notes"}]}"#,
        )
        .unwrap();
        let out = ledger_findings(&cfg, &ledger, &plugins);
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].subject, "speech");
        assert!(out[0].message.contains("vynm adopt speech"));
    }

    #[test]
    fn uses_interface_is_satisfied_by_any_implementation() {
        let ms = vec![
            (
                "daemon".to_string(),
                json!({"uses": ["stt@1", "tts@1"], "actions": []}),
            ),
            (
                "speech".to_string(),
                json!({"implements": ["stt@1"], "actions": []}),
            ),
            (
                "bad".to_string(),
                json!({"requires": ["tts@1"], "uses": ["nope@9"], "actions": []}),
            ),
        ];
        let out = dependency_findings(&ms);
        let daemon: Vec<_> = out.iter().filter(|x| x.subject == "daemon").collect();
        assert_eq!(daemon.len(), 1, "{out:?}");
        assert_eq!(daemon[0].level, Level::Warn);
        assert!(daemon[0].message.contains("tts@1") && !daemon[0].message.contains("stt@1"));
        assert!(out.iter().any(|x| x.subject == "bad"
            && x.level == Level::Fail
            && x.message.contains("requires names plugins only")));
        assert!(out.iter().any(|x| x.subject == "bad"
            && x.level == Level::Warn
            && x.message.contains("unknown interface nope@9")));
    }
    #[test]
    fn providers_resolve_collisions_and_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let mk = |id: &str, actions: serde_json::Value| -> PluginDef {
            let d = dir.path().join(id);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("plugin.json"),
                json!({"plugin_id": id, "version": "0.1.0", "binary": id, "permissions": [],
                       "kernel_compatibility_range": {"min": "0.0.1", "max": "*"},
                       "actions": actions})
                .to_string(),
            )
            .unwrap();
            def(id, d.join(id).to_str().unwrap())
        };
        let stt = json!([
            "stt_listen_start",
            "stt_listen_stop",
            "stt_models",
            "stt_transcribe"
        ]);
        let mut cfg = Config {
            plugins: vec![mk("stt", stt.clone()), mk("speech", stt)],
            ..Default::default()
        };
        let fails = |cfg: &Config| -> Vec<String> {
            check_config(cfg)
                .into_iter()
                .filter(|x| x.level == Level::Fail && x.subject == "config")
                .map(|x| x.message)
                .collect()
        };
        let f0 = fails(&cfg);
        assert_eq!(f0.len(), 4, "{f0:?}");
        assert!(f0[0].contains("providers: {stt:"), "{f0:?}");

        cfg.providers.insert("stt".into(), "speech".into());
        assert!(fails(&cfg).is_empty(), "{:?}", fails(&cfg));

        cfg.providers.insert("stt".into(), "ghost".into());
        let f2 = fails(&cfg);
        assert!(
            f2.iter().any(|m| m.contains("ghost is not configured")),
            "{f2:?}"
        );

        cfg.providers.clear();
        cfg.providers.insert("nope".into(), "speech".into());
        assert!(fails(&cfg)
            .iter()
            .any(|m| m.contains("unknown interface nope")));
    }
}
