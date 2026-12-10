pub mod call;
pub mod complete;
pub mod device;
pub mod devices;
pub mod doctor;
pub mod health;
pub mod plugin;
pub mod tls;
pub mod token;

use clap::{Parser, Subcommand};
use clap_complete::Shell;
use device::DeviceCmd;
use plugin::PluginCmd;
use std::path::PathBuf;
use tls::TlsCmd;
use token::TokenCmd;

/// Default for every `--config`: `$VYN_CONFIG` > `./config.yaml` when it
/// exists (dev checkouts) > `~/.config/vyn/config.yaml`, the file the
/// installer seeds and `vynm` reads. Same chain as vynm's
/// `effective_config_path`, so both tools pick the same file
/// (docs/VYN_PRODUCT_LAYOUT.md §2). An explicit `--config` always wins.
pub fn default_config_path() -> String {
    resolve_config_path(
        std::env::var("VYN_CONFIG").ok(),
        std::path::Path::new("config.yaml").exists(),
        std::env::var("HOME").ok(),
    )
}

/// `~/.config/vyn/config.yaml`, when `$HOME` is set.
fn xdg_config_path(home: Option<String>) -> Option<String> {
    home.map(|h| {
        PathBuf::from(h)
            .join(".config/vyn/config.yaml")
            .to_string_lossy()
            .into_owned()
    })
}

/// When `vyn` resolved to the cwd `config.yaml` while the product config
/// also exists, the cwd file silently wins — say so (VYN_PRODUCT_LAYOUT §2).
pub fn config_shadow_note(resolved: &str) -> Option<String> {
    shadow_note(
        resolved,
        std::env::var_os("VYN_CONFIG").is_some_and(|v| !v.is_empty()),
        xdg_config_path(std::env::var("HOME").ok()).filter(|p| std::path::Path::new(p).exists()),
    )
}

fn shadow_note(resolved: &str, env_set: bool, existing_xdg: Option<String>) -> Option<String> {
    if env_set || resolved != "config.yaml" {
        return None;
    }
    existing_xdg.map(|xdg| {
        format!(
            "note: ./config.yaml in the current directory shadows {xdg}; \
             pass --config or set VYN_CONFIG to pick one explicitly"
        )
    })
}

fn resolve_config_path(
    env: Option<String>,
    cwd_config_exists: bool,
    home: Option<String>,
) -> String {
    if let Some(p) = env.filter(|p| !p.is_empty()) {
        return p;
    }
    if cwd_config_exists {
        return "config.yaml".to_string();
    }
    xdg_config_path(home).unwrap_or_else(|| "config.yaml".to_string())
}

#[derive(Parser)]
#[command(name = "vyn", about = "vynkor kernel control", version = env!("CARGO_PKG_VERSION"))]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Manage plugins (list/start/stop/logs; marketplace via vynm).
    Plugin {
        #[command(subcommand)]
        cmd: PluginCmd,

        #[arg(short, long, default_value_t = default_config_path())]
        config: String,

        /// JWT bearer token for a secured kernel. Falls back to VYN_JWT_TOKEN.
        #[arg(long)]
        token: Option<String>,
    },
    /// List devices ever seen by the kernel (D-04) — identity, os, state,
    /// last seen, capabilities.
    Devices {
        #[arg(short, long, default_value_t = default_config_path())]
        config: String,

        /// JWT bearer token for a secured kernel. Falls back to VYN_JWT_TOKEN.
        #[arg(long)]
        token: Option<String>,
    },
    /// Mint JWTs offline (D-07) — per-device tokens for remote device agents —
    /// and print per-plugin frame-MAC secrets for externally launched plugins.
    /// Reads jwt_secret from the config file; the kernel need not be running.
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,

        #[arg(short, long, default_value_t = default_config_path())]
        config: String,
    },
    /// Pair a remote device agent by QR code (D-14 companion) — render a
    /// `vynkor://pair` QR/link with the host URL, device id, JWT, frame-MAC
    /// secret, and served TLS cert so the Android app can scan-and-connect.
    Device {
        #[command(subcommand)]
        cmd: DeviceCmd,

        #[arg(short, long, default_value_t = default_config_path())]
        config: String,
    },
    /// Inspect the gateway's TLS material (CD-08) — served cert and its
    /// SHA-256 fingerprint for checking a phone's pin.
    Tls {
        #[command(subcommand)]
        cmd: TlsCmd,

        #[arg(short, long, default_value_t = default_config_path())]
        config: String,
    },
    /// Start the kernel daemon (background by default, --foreground to stay attached).
    Start {
        #[arg(short, long)]
        foreground: bool,

        #[arg(short, long)]
        port: Option<u16>,

        #[arg(short, long, default_value_t = default_config_path())]
        config: String,

        #[arg(short, long)]
        debug: bool,

        /// Kernel role: host (default) or client (mirrors plugins to a host kernel, D-06).
        #[arg(long, value_parser = ["client", "host"])]
        role: Option<String>,

        /// Host kernel base URL for the client bridge; http/https base gets /ws appended (D-06).
        #[arg(long)]
        bridge_url: Option<String>,

        /// JWT for the host kernel's WS gateway (D-06).
        #[arg(long)]
        bridge_token: Option<String>,

        /// Host kernel's jwt_secret, needed to derive the bridge frame MAC key (D-06).
        #[arg(long)]
        bridge_secret: Option<String>,

        /// Local plugin id to mirror to the host; repeatable (D-06).
        #[arg(long)]
        bridge_mirror: Vec<String>,
    },

    /// Stop the running kernel daemon.
    Stop {
        #[arg(short, long, default_value_t = default_config_path())]
        config: String,
    },
    /// Stop and start the kernel daemon.
    Restart {
        #[arg(short, long, default_value_t = default_config_path())]
        config: String,

        #[arg(short, long)]
        debug: bool,
    },
    /// Show kernel status — pid, and when running every plugin's state.
    Status {
        #[arg(short, long, default_value_t = default_config_path())]
        config: String,

        /// Skip the HEALTH column (no `<slug>_status` calls to plugins).
        #[arg(long)]
        no_health: bool,

        /// JWT bearer token for a secured kernel. Falls back to VYN_JWT_TOKEN.
        #[arg(long)]
        token: Option<String>,
    },
    /// Preflight check: config, plugin binaries and manifests, colliding
    /// actions, sandbox support. Works with the kernel stopped; exits 1 on
    /// any problem.
    Doctor {
        #[arg(short, long, default_value_t = default_config_path())]
        config: String,
    },
    /// Call a plugin action through the running kernel and print its result
    /// (`data_json`). Params: inline JSON, `@file`, or `-` for stdin.
    /// Exits 1 when the action fails.
    Call {
        /// Action name, e.g. `notes_list`.
        action: String,
        /// JSON params (default `{}`), `@path` or `-`.
        params: Option<String>,
        /// How long the kernel waits for the provider, in ms.
        #[arg(short, long, default_value_t = crate::cli::call::DEFAULT_TIMEOUT_MS)]
        timeout_ms: u32,
        /// Extra permission for the call (repeatable), e.g. `network`. The
        /// one the provider declares for the action is added automatically.
        #[arg(long = "permission")]
        permissions: Vec<String>,
        /// Send the call to exactly this plugin when several declare the
        /// action (otherwise config `providers:` decides).
        #[arg(long)]
        target: Option<String>,
        #[arg(short, long, default_value_t = default_config_path())]
        config: String,
    },
    /// Print the last N lines of the kernel log file.
    Logs {
        #[arg(short, long, default_value = "20")]
        lines: usize,

        #[arg(short, long, default_value_t = default_config_path())]
        config: String,
    },
    /// Generate shell completion scripts for the given shell.
    Completions { shell: Shell },
    #[command(name = "__complete-slugs", hide = true)]
    CompleteSlugs,
    /// Internal sandbox shim entrypoint (R9-02): re-exec'd by the supervisor
    /// to run a plugin inside a private PID namespace. Hidden from help.
    #[cfg(target_os = "linux")]
    #[command(name = "__shim", hide = true)]
    Shim {
        /// Plugin binary to run inside the namespace.
        plugin_binary: PathBuf,
        /// Plugin argv, passed through verbatim.
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        args: Vec<String>,
    },
}

#[cfg(test)]
mod config_path_tests {
    use super::resolve_config_path;

    #[test]
    fn env_wins_over_everything() {
        let p = resolve_config_path(Some("/etc/vyn.yaml".into()), true, Some("/home/u".into()));
        assert_eq!(p, "/etc/vyn.yaml");
    }

    #[test]
    fn empty_env_is_ignored() {
        let p = resolve_config_path(Some(String::new()), false, Some("/home/u".into()));
        assert_eq!(p, "/home/u/.config/vyn/config.yaml");
    }

    #[test]
    fn cwd_config_beats_xdg_when_present() {
        let p = resolve_config_path(None, true, Some("/home/u".into()));
        assert_eq!(p, "config.yaml");
    }

    #[test]
    fn falls_back_to_xdg_product_config() {
        let p = resolve_config_path(None, false, Some("/home/u".into()));
        assert_eq!(p, "/home/u/.config/vyn/config.yaml");
    }

    #[test]
    fn shadow_note_only_when_cwd_config_hides_existing_xdg() {
        let xdg = Some("/home/u/.config/vyn/config.yaml".to_string());
        assert!(super::shadow_note("config.yaml", false, xdg.clone())
            .unwrap()
            .contains("/home/u/.config/vyn/config.yaml"));
        // VYN_CONFIG chose explicitly, the XDG file is missing, or the
        // XDG file itself was picked: nothing to say
        assert!(super::shadow_note("config.yaml", true, xdg.clone()).is_none());
        assert!(super::shadow_note("config.yaml", false, None).is_none());
        assert!(super::shadow_note("/home/u/.config/vyn/config.yaml", false, xdg).is_none());
    }

    #[test]
    fn no_home_keeps_legacy_default() {
        assert_eq!(resolve_config_path(None, false, None), "config.yaml");
    }
}

/// The bearer token for the local kernel's HTTP API: `--token`, then
/// `VYN_JWT_TOKEN`, then a 60 s kernel-admin token minted from the config's
/// `jwt_secret` (whoever runs `vyn` on the host can already read it). None
/// when there is none of these: the kernel then runs without auth.
pub fn api_token(
    explicit: Option<String>,
    env: Option<String>,
    cfg: &crate::utils::config::Config,
) -> anyhow::Result<Option<String>> {
    if let Some(t) = explicit.or(env).filter(|t| !t.is_empty()) {
        return Ok(Some(t));
    }
    match &cfg.jwt_secret {
        Some(secret) => Ok(Some(mint_admin_token(secret, cfg.jwt_audience.clone())?)),
        None => Ok(None),
    }
}

/// Short-lived kernel-admin token signed with the local jwt_secret.
pub(crate) fn mint_admin_token(secret: &str, audience: Option<String>) -> anyhow::Result<String> {
    Ok(crate::auth::jwt::mint_device_token(
        secret.as_bytes(),
        "vyn-cli",
        vec![crate::proto::vynkor::PermissionType::PermissionKernelAdmin
            .as_str_name()
            .to_string()],
        vec![],
        60,
        &audience.unwrap_or_else(|| "vynkor".to_string()),
    )?)
}

#[cfg(test)]
mod token_tests {
    use super::*;
    use crate::auth::jwt::JwtValidator;
    use crate::utils::config::Config;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn with_secret() -> Config {
        Config {
            jwt_secret: Some(SECRET.into()),
            ..Config::default()
        }
    }

    #[test]
    fn explicit_then_env_token_win() {
        let cfg = with_secret();
        assert_eq!(
            api_token(Some("a".into()), Some("b".into()), &cfg).unwrap(),
            Some("a".into())
        );
        assert_eq!(
            api_token(None, Some("b".into()), &cfg).unwrap(),
            Some("b".into())
        );
    }

    #[test]
    fn local_secret_mints_a_short_admin_token() {
        let cfg = with_secret();
        let token = api_token(None, None, &cfg).unwrap().expect("minted");
        let claims = JwtValidator::new(SECRET.as_bytes())
            .validate(&token)
            .unwrap();
        assert_eq!(claims.sub, "vyn-cli");
        assert_eq!(
            claims.permissions,
            vec!["PERMISSION_KERNEL_ADMIN".to_string()]
        );
        assert!(claims.exp - claims.iat <= 60);
    }

    #[test]
    fn no_secret_no_token() {
        assert_eq!(api_token(None, None, &Config::default()).unwrap(), None);
    }
}
