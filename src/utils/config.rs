use serde::Deserialize;
use std::path::{Path, PathBuf};
use tracing::warn;

/// One plugin entry in the `plugins:` list in config.yaml.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
pub struct PluginDef {
    pub id: String,
    pub binary: String,
    #[serde(default = "default_restart_policy")]
    pub restart: String,
    #[serde(default = "default_max_restarts")]
    pub max_restarts: u32,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub sandbox: bool,
    /// With `sandbox: true`, keep the host network (skip the private network
    /// namespace) while every other isolation stays: user and PID
    /// namespaces, Landlock, rlimits, cgroup. For plugins that talk to the
    /// LAN or the internet themselves (`network`, `mqtt`, `home`,
    /// `presence`). Honored only when the plugin's plugin.json declares
    /// `PERMISSION_NETWORK`; otherwise the kernel warns and isolates the
    /// network as usual.
    #[serde(default)]
    pub sandbox_network: bool,
    /// Event types (patterns with `*`) this plugin may subscribe to beyond
    /// its plugin.json `events` and the defaults (`system.*`, its own
    /// `plugin.<id>.*`) — e.g. the triggers an `automations` setup reacts
    /// to. Subscriptions outside the allowlist are dropped with a warning.
    #[serde(default)]
    pub allowed_events: Vec<String>,
    /// Seconds to wait after SIGTERM before SIGKILL on shutdown. 0 = default (5s).
    #[serde(default)]
    pub grace_seconds: u32,
    /// Process cap (cgroup `pids.max`). Unset = `runner::DEFAULT_MAX_PROCS`.
    /// Applied to every plugin, not just sandboxed ones.
    #[serde(default)]
    pub max_procs: Option<u64>,
    /// RLIMIT_AS cap in MiB. Unset = `runner::DEFAULT_MAX_VMEM_MB` (2048).
    /// 0 = unlimited (RLIM_INFINITY). Applied to every plugin, not just
    /// sandboxed ones.
    #[serde(default)]
    pub max_vmem_mb: Option<u64>,
    /// Do not spawn at boot; the first action call to this plugin starts it.
    #[serde(default)]
    pub lazy: bool,
    /// Seconds idle before a lazy plugin is stopped again. Unset =
    /// `Config.lazy_idle_stop_secs`.
    #[serde(default)]
    pub idle_stop_secs: Option<u64>,
    /// Permissions granted to this plugin by the operator. Any permission declared
    /// in plugin.json but absent here causes the kernel to refuse to load the plugin.
    /// Empty list means "allow all declared permissions" (no restriction).
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Permissions this plugin gets besides those in its plugin.json: the
    /// operator's own decision, e.g. `[network]` for `automations`, whose
    /// rules call actions of other plugins. They go into the token the kernel
    /// makes for the plugin; a non-empty `permissions:` list still limits them.
    /// The plugin must ask for them when it registers on a kernel without auth.
    #[serde(default)]
    pub extra_permissions: Vec<String>,
    /// Landlock filesystem ceiling for sandboxed plugins (R9-03): `full`
    /// (no restriction, default), `read-only`, or `none`. Only enforced when
    /// `sandbox: true` and the kernel supports Landlock.
    #[serde(default)]
    pub max_fs_access: Option<String>,
    /// Read-only paths granted to a restricted plugin (besides its own binary
    /// dir and system library dirs). Honored when `max_fs_access: read-only`.
    #[serde(default)]
    pub readonly_paths: Vec<PathBuf>,
    /// Writable paths granted to a restricted plugin. Honored when
    /// `max_fs_access` is `read-only` or `none`.
    #[serde(default)]
    pub writable_paths: Vec<PathBuf>,
}

fn default_restart_policy() -> String {
    "on-failure".to_string()
}
fn default_max_restarts() -> u32 {
    5
}

/// Kernel role (D-06). `Client` turns this kernel into a remote device: it
/// mirrors configured plugins to a host kernel over WebSocket, where they
/// register as `device.<cap>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    #[default]
    Host,
    Client,
}

/// Bridge settings for `role: client`. The client kernel connects to the host
/// kernel's WS gateway (`host_url` + `/ws`), registers each mirrored capability
/// as `device.<cap>`, and relays traffic between its local plugins and the host.
/// `token` is the JWT the client presents (host gateway auth); `secret` is the
/// host kernel's `jwt_secret` value, needed to derive the per-session frame MAC
/// key (the token alone cannot — the nonce is derived from the shared secret).
#[derive(Debug, Deserialize, Clone)]
pub struct BridgeConfig {
    /// Host kernel base URL (`http://`/`https://` or full `ws://`/`wss://`).
    /// A base URL gets `/ws` appended; a ws(s) URL is used verbatim.
    /// Optional when `transports` is set; setting both is a boot error.
    #[serde(default)]
    pub host_url: String,
    /// Ordered connection methods, first that connects wins. Replaces
    /// `host_url` + `ca_cert_path` when non-empty.
    #[serde(default)]
    pub transports: Vec<TransportConfig>,
    /// JWT for the host's WS gateway. Optional when the host runs
    /// `allow_no_auth: true`.
    #[serde(default)]
    pub token: Option<String>,
    /// Host kernel's `jwt_secret`. Required on a secured host.
    #[serde(default)]
    pub secret: Option<String>,
    /// Local plugin ids to mirror to the host (each becomes `device.<cap>`).
    /// Must be a subset of `plugins`.
    #[serde(default)]
    pub mirror: Vec<String>,
    /// PEM of the host's served cert; when set, wss:// trusts exactly this cert
    /// under any name (pairing-link pinning, same as the phone app).
    #[serde(default)]
    pub ca_cert_path: Option<std::path::PathBuf>,
    /// WS ping interval; a host silent for 3x this is declared dead. 0 is
    /// invalid and clamped to the default.
    #[serde(default = "default_bridge_keepalive")]
    pub keepalive_secs: u64,
}

/// One way to reach the host kernel.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum TransportConfig {
    Direct {
        url: String,
        #[serde(default)]
        ca_cert_path: Option<PathBuf>,
    },
    Relay {
        url: String,
        #[serde(default)]
        key: Option<String>,
    },
}

impl BridgeConfig {
    /// `transports` if set, else the legacy `host_url` + `ca_cert_path` as one
    /// direct transport.
    pub fn effective_transports(&self) -> Vec<TransportConfig> {
        if !self.transports.is_empty() {
            return self.transports.clone();
        }
        vec![TransportConfig::Direct {
            url: self.host_url.clone(),
            ca_cert_path: self.ca_cert_path.clone(),
        }]
    }
}

fn default_bridge_keepalive() -> u64 {
    15
}

impl Default for BridgeConfig {
    fn default() -> Self {
        BridgeConfig {
            host_url: String::new(),
            transports: Vec::new(),
            token: None,
            secret: None,
            mirror: Vec::new(),
            ca_cert_path: None,
            keepalive_secs: default_bridge_keepalive(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    #[serde(default = "default_pid_path")]
    pub pid_file: PathBuf,
    #[serde(default = "default_log_path")]
    pub log_file: PathBuf,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "default_socket_path")]
    pub socket_path: String,
    #[serde(default)]
    pub jwt_secret: Option<String>,
    /// Explicit opt-out: allow the kernel to start with no JWT auth. Insecure —
    /// any local process can register as any plugin. Must be set deliberately.
    #[serde(default)]
    pub allow_no_auth: bool,
    /// Migration escape hatch: when true, local plugins MAC their frames with
    /// the master `jwt_secret` (pre-2026-09-25 behavior) instead of the
    /// per-plugin key `plugin_mac_secret(jwt_secret, plugin_id)`. Insecure —
    /// every plugin then holds a secret that can mint any JWT. Remove once all
    /// externally launched plugins use `vyn token plugin-secret`.
    #[serde(default)]
    pub legacy_plugin_mac: bool,
    /// Kernel role (D-06). Host by default; `client` enables the bridge.
    #[serde(default)]
    pub role: Role,
    /// Bridge settings, required when `role: client`.
    #[serde(default)]
    pub bridge: Option<BridgeConfig>,
    /// D-06 (host): which local plugins of each bridged device may call host
    /// actions, keyed by device id — e.g. `laptop: [daemon]`, `phone: ["*"]`.
    /// A device's relayed calls are stamped `<device>.<plugin>`; `"*"` also
    /// admits the device's own unnamed calls. Unset = no filtering (stamping
    /// still applies); set = default-deny for any device not listed.
    #[serde(default)]
    pub device_callers: Option<std::collections::HashMap<String, Vec<String>>>,
    /// Stable device identifier advertised to the host. Defaults to `$HOSTNAME`.
    #[serde(default)]
    pub device_id: Option<String>,
    /// Plugins to auto-spawn on kernel start. Empty by default.
    #[serde(default)]
    pub plugins: Vec<PluginDef>,
    /// Directory of per-plugin drop-in config files (R10-01). Each `*.yaml`
    /// file carries exactly one plugin entry; they are globbed and merged
    /// into `plugins` in filename-sort order, after any inline `plugins:`
    /// entries. Default: `<config dir>/plugins.d/`. The inline list stays
    /// supported (deprecated) so existing configs keep booting.
    #[serde(default)]
    pub plugins_dir: Option<PathBuf>,
    #[serde(default = "default_watchdog_interval")]
    pub watchdog_interval_secs: u64,
    #[serde(default = "default_watchdog_timeout")]
    pub watchdog_timeout_secs: u64,
    #[serde(default = "default_log_buffer_lines")]
    pub log_buffer_lines: usize,
    /// Maximum concurrent UDS plugin connections. Excess connections are dropped immediately.
    #[serde(default = "default_max_connections")]
    pub max_connections: usize,
    /// HTTP API rate limit: sustained requests per second per JWT token. Default 100.
    #[serde(default)]
    pub api_rate_limit_rps: Option<u32>,
    /// HTTP API rate limit: burst allowance per JWT token on top of sustained rate. Default 20.
    #[serde(default)]
    pub api_rate_limit_burst: Option<u32>,
    /// Per-plugin IPC send rate limit (messages per second per connection). None = unlimited.
    /// Exceeding the limit sends ERR_RATE_LIMITED without disconnecting the plugin.
    #[serde(default)]
    pub ipc_rate_limit_rps: Option<u32>,
    /// FND-01: which plugin serves an interface when several implement it,
    /// e.g. `stt: speech`. Interface names come from vynkor-wire's catalog
    /// (`vynkor_wire::interfaces`); every action of the interface routes to
    /// that plugin, or fails with a clear reason when it is not running.
    #[serde(default)]
    pub providers: std::collections::HashMap<String, String>,
    /// FND-01: per-action override, wins over `providers:`
    /// (`tts_speak_stream: tts`).
    #[serde(default)]
    pub action_providers: std::collections::HashMap<String, String>,
    /// R6-03: per-(caller, provider) action rate limit — requests/second one calling
    /// plugin may send through one action provider. None = unlimited. Exceeding sends
    /// ActionResponse{status: ACTION_QUOTA_EXCEEDED} without forwarding to the provider.
    #[serde(default)]
    pub action_caller_rate_limit_rps: Option<u32>,
    /// R6-03: per-(caller, provider) max simultaneous pending actions one calling
    /// plugin may have in flight against one action provider. None = unlimited.
    #[serde(default)]
    pub action_caller_max_concurrent: Option<u32>,
    /// R6-04: seconds of inactivity (no chunk traffic) after which an
    /// *accepted* streaming session is force-terminated with
    /// ActionStreamAbort{reason: "idle timeout"} to both sides. None =
    /// disabled (accepted sessions may live indefinitely), matching R6-03's
    /// "unset = unlimited" convention. Only applies post-acceptance — the
    /// accept/reject window is still governed by ActionRequest.timeout_ms.
    #[serde(default)]
    pub session_idle_timeout_secs: Option<u32>,
    /// Interval (seconds) between the router's periodic prune sweep (evict
    /// idle rate-limit keys, sweep expired actions, sweep idle sessions).
    /// Default: 60s in production. Tests set this to 2–5s for fast timeout
    /// coverage.
    #[serde(default = "default_prune_interval_secs")]
    pub prune_interval_secs: u64,
    /// TLS for the network path — **on by default** (D-07). When no
    /// cert/key are configured the kernel generates a self-signed pair on
    /// first start; set `tls: false` to serve plain HTTP (insecure).
    #[serde(default = "default_tls")]
    pub tls: bool,
    /// TLS certificate (PEM). Pair with `tls_key_path`; one without the other
    /// is a boot error (see `resolve_tls_paths`).
    #[serde(default)]
    pub tls_cert_path: Option<PathBuf>,
    /// TLS private key (PEM).
    #[serde(default)]
    pub tls_key_path: Option<PathBuf>,
    /// Audience the kernel requires in every accepted JWT (D-07). Unset =
    /// any `aud` accepted (pre-D-07 behaviour). `vyn token mint` defaults
    /// its `--aud` to this value.
    #[serde(default)]
    pub jwt_audience: Option<String>,
    /// Explicit bind address override (D-07). Default: `0.0.0.0` when
    /// `role: host` and auth is configured (remote devices can reach it),
    /// else `127.0.0.1`.
    #[serde(default)]
    pub bind: Option<String>,
    /// Seconds a JWT-authenticated WS connection may stay unregistered
    /// before the gateway drops it (D-07, closes the "never registers → no
    /// frame-MAC" gap). Registering arms the session MAC key.
    #[serde(default = "default_ws_register_timeout_secs")]
    pub ws_register_timeout_secs: u64,
    /// Seconds between credential re-checks on a paired device's open WS
    /// connection: `vyn device revoke`/`remove` closes a live session within
    /// this bound, not only at the next reconnect. 0 disables.
    #[serde(default = "default_ws_device_recheck_secs")]
    pub ws_device_recheck_secs: u64,
    // registry_url / marketplace_public_key / registry_cache_ttl_secs moved
    // to vynm with the marketplace (V-07); vynm reads them from this same
    // file. no deny_unknown_fields here, so old configs keep loading.
    /// Base directory for scratch/cache files (marketplace registry cache, plugin
    /// install staging). Defaults to a per-user private dir — never the shared
    /// `/tmp` (AUDIT M-09) — via `XDG_RUNTIME_DIR`/`/run/user/<uid>`/`~/.local/state/vyn/run`.
    #[serde(default = "default_tmp_dir")]
    pub tmp_dir: PathBuf,
    /// Default action timeout (ms) when a plugin's `ActionRequest.timeout_ms` is 0.
    #[serde(default = "default_action_timeout_ms")]
    pub action_timeout_ms: u32,
    /// Base delay (ms) for exponential plugin restart backoff: `base * 2^restart_count`.
    #[serde(default = "default_restart_backoff_base_ms")]
    pub restart_backoff_base_ms: u64,
    /// Ceiling (ms) for exponential plugin restart backoff.
    #[serde(default = "default_restart_backoff_max_ms")]
    pub restart_backoff_max_ms: u64,
    /// Seconds to wait after SIGTERM before SIGKILL when a plugin doesn't set its
    /// own `grace_seconds`. Overridable per-plugin via `plugins[].grace_seconds`.
    #[serde(default = "default_grace_seconds")]
    pub default_grace_seconds: u32,
    /// Max delivery attempts for an event before the event bus marks it dead.
    #[serde(default = "default_event_max_retries")]
    pub event_max_retries: u32,
    /// Seconds terminal (delivered/dead) events are kept in `events.db` before
    /// being pruned.
    #[serde(default = "default_event_retention_secs")]
    pub event_retention_secs: u64,
    /// Capacity of the kernel's inbound IPC message channel (backpressure bound).
    #[serde(default = "default_router_channel_capacity")]
    pub router_channel_capacity: usize,
    /// Seconds an incomplete fragmented message is retained before being
    /// discarded (fragment-reassembly memory bound).
    #[serde(default = "default_fragment_timeout_secs")]
    pub fragment_timeout_secs: u64,
    /// Max concurrent in-flight fragment-reassembly streams per connection.
    #[serde(default = "default_max_reassembly_streams")]
    pub max_reassembly_streams: usize,
    /// Consecutive protocol errors from one connection before it is throttled.
    #[serde(default = "default_max_conn_errors")]
    pub max_conn_errors: u32,
    /// Cap on the per-connection error-budget map before idle entries are pruned.
    #[serde(default = "default_max_tracked_error_conns")]
    pub max_tracked_error_conns: usize,
    /// Seconds to wait for a WebSocket upgrade handshake before returning 408.
    #[serde(default = "default_ws_handshake_timeout_secs")]
    pub ws_handshake_timeout_secs: u64,
    /// Maximum concurrent WebSocket gateway connections. Excess upgrade requests
    /// are rejected with 503 before the handshake completes (T-09; mirrors
    /// `max_connections` for the UDS listener).
    #[serde(default = "default_max_ws_connections")]
    pub max_ws_connections: usize,
    /// Max size (bytes) of a downloaded plugin archive before install is aborted.
    #[serde(default = "default_max_archive_bytes")]
    pub max_archive_bytes: u64,
    /// Max total decompressed size (bytes) an installed archive may extract to.
    #[serde(default = "default_max_extracted_bytes")]
    pub max_extracted_bytes: u64,
    /// Max number of entries an installed archive may contain.
    #[serde(default = "default_max_archive_entries")]
    pub max_archive_entries: usize,
    /// Default idle seconds before a lazy plugin is stopped.
    #[serde(default = "default_lazy_idle_stop_secs")]
    pub lazy_idle_stop_secs: u64,
    /// How long a first call to a lazy plugin waits for it to register.
    #[serde(default = "default_lazy_start_timeout_ms")]
    pub lazy_start_timeout_ms: u64,
    /// Path this config was loaded from — used by reload_config kernel command.
    #[serde(skip)]
    pub config_file: Option<String>,
}

/// Public so SDKs resolve the same default as the kernel when
/// `VYN_SOCKET_PATH` is not set.
pub use vynkor_wire::socket::default_socket_path;

fn default_port() -> u16 {
    8000
}
fn default_log_level() -> String {
    "info".to_string()
}

/// pid/log files got the same symlink-attack surface as the socket
/// (AUDIT M-09) — default them out of the shared `/tmp` the same way.
/// see ipc/server.rs for the socket-perms rationale.
fn default_pid_path() -> PathBuf {
    vynkor_wire::socket::default_private_dir()
        .map(|dir| dir.join("vyn.pid"))
        .unwrap_or_else(|| PathBuf::from("vyn.pid"))
}

fn default_log_path() -> PathBuf {
    vynkor_wire::socket::default_private_dir()
        .map(|dir| dir.join("vyn.log"))
        .unwrap_or_else(|| PathBuf::from("vyn.log"))
}

/// Per-user data dir for the event store, paired devices and per-plugin
/// state: `$XDG_DATA_HOME/vyn/data`, else `~/.local/share/vyn/data`.
/// S2: never world-writable `/tmp` (a local user could pre-create the path
/// and forge pending events). FND-07: never the runtime dir either, which
/// is a tmpfs wiped at every reboot.
fn default_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join("vyn").join("data");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("vyn")
            .join("data");
    }
    PathBuf::from("vyn-data")
}

/// Where kernels before 0.1.10 kept their data when `data_dir` was unset:
/// the runtime dir. Returned only while it still exists, so startup can say
/// that data is left behind there.
pub fn legacy_runtime_data_dir() -> Option<PathBuf> {
    let dir = vynkor_wire::socket::default_private_dir()?.join("vyn-data");
    dir.is_dir().then_some(dir)
}

fn default_watchdog_interval() -> u64 {
    30
}
fn default_watchdog_timeout() -> u64 {
    10
}
fn default_log_buffer_lines() -> usize {
    1000
}
fn default_max_connections() -> usize {
    1024
}
fn default_prune_interval_secs() -> u64 {
    60
}
/// Per-user private scratch dir — mirrors `default_pid_path`/`default_log_path`'s
/// refusal to fall back into the shared, world-writable `/tmp` (AUDIT M-09).
fn default_tmp_dir() -> PathBuf {
    vynkor_wire::socket::default_private_dir().unwrap_or_else(std::env::temp_dir)
}
fn default_action_timeout_ms() -> u32 {
    30_000
}
fn default_restart_backoff_base_ms() -> u64 {
    100
}
fn default_restart_backoff_max_ms() -> u64 {
    30_000
}
fn default_grace_seconds() -> u32 {
    5
}
fn default_event_max_retries() -> u32 {
    5
}
fn default_event_retention_secs() -> u64 {
    3600
}
fn default_router_channel_capacity() -> usize {
    1024
}
fn default_fragment_timeout_secs() -> u64 {
    30
}
fn default_max_reassembly_streams() -> usize {
    64
}
fn default_max_conn_errors() -> u32 {
    16
}
fn default_max_tracked_error_conns() -> usize {
    8192
}
fn default_ws_handshake_timeout_secs() -> u64 {
    5
}
fn default_ws_register_timeout_secs() -> u64 {
    10
}
fn default_ws_device_recheck_secs() -> u64 {
    10
}
fn default_tls() -> bool {
    true
}
fn default_max_ws_connections() -> usize {
    1024
}
fn default_max_archive_bytes() -> u64 {
    256 * 1024 * 1024
}
fn default_max_extracted_bytes() -> u64 {
    1024 * 1024 * 1024
}
fn default_lazy_idle_stop_secs() -> u64 {
    600
}
fn default_lazy_start_timeout_ms() -> u64 {
    10_000
}
fn default_max_archive_entries() -> usize {
    10_000
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: default_port(),
            log_level: default_log_level(),
            pid_file: default_pid_path(),
            log_file: default_log_path(),
            data_dir: default_data_dir(),
            socket_path: default_socket_path(),
            jwt_secret: None,
            allow_no_auth: false,
            legacy_plugin_mac: false,
            role: Role::Host,
            bridge: None,
            device_callers: None,
            device_id: None,
            plugins: vec![],
            plugins_dir: None,
            watchdog_interval_secs: default_watchdog_interval(),
            watchdog_timeout_secs: default_watchdog_timeout(),
            log_buffer_lines: default_log_buffer_lines(),
            max_connections: default_max_connections(),
            api_rate_limit_rps: None,
            api_rate_limit_burst: None,
            ipc_rate_limit_rps: None,
            providers: std::collections::HashMap::new(),
            action_providers: std::collections::HashMap::new(),
            action_caller_rate_limit_rps: None,
            action_caller_max_concurrent: None,
            session_idle_timeout_secs: None,
            prune_interval_secs: default_prune_interval_secs(),
            tls: default_tls(),
            tls_cert_path: None,
            tls_key_path: None,
            jwt_audience: None,
            bind: None,
            ws_register_timeout_secs: default_ws_register_timeout_secs(),
            ws_device_recheck_secs: default_ws_device_recheck_secs(),
            tmp_dir: default_tmp_dir(),
            action_timeout_ms: default_action_timeout_ms(),
            restart_backoff_base_ms: default_restart_backoff_base_ms(),
            restart_backoff_max_ms: default_restart_backoff_max_ms(),
            default_grace_seconds: default_grace_seconds(),
            event_max_retries: default_event_max_retries(),
            event_retention_secs: default_event_retention_secs(),
            router_channel_capacity: default_router_channel_capacity(),
            fragment_timeout_secs: default_fragment_timeout_secs(),
            max_reassembly_streams: default_max_reassembly_streams(),
            max_conn_errors: default_max_conn_errors(),
            max_tracked_error_conns: default_max_tracked_error_conns(),
            ws_handshake_timeout_secs: default_ws_handshake_timeout_secs(),
            max_ws_connections: default_max_ws_connections(),
            max_archive_bytes: default_max_archive_bytes(),
            max_extracted_bytes: default_max_extracted_bytes(),
            max_archive_entries: default_max_archive_entries(),
            lazy_idle_stop_secs: default_lazy_idle_stop_secs(),
            lazy_start_timeout_ms: default_lazy_start_timeout_ms(),
            config_file: None,
        }
    }
}

/// FND-01: action name → the plugin that must serve it, from `providers:`
/// (every action of each named interface) and `action_providers:` (which
/// wins). Interfaces missing from the catalog are returned in the error list
/// so callers can warn; they add no preference.
pub fn action_preferences(
    cfg: &Config,
) -> (std::collections::HashMap<String, String>, Vec<String>) {
    let mut prefs = std::collections::HashMap::new();
    let mut unknown = Vec::new();
    let mut ifaces: Vec<(&String, &String)> = cfg.providers.iter().collect();
    ifaces.sort();
    for (iface, plugin) in ifaces {
        let defs: Vec<_> = vynkor_wire::interfaces::catalog()
            .iter()
            .filter(|i| &i.name == iface)
            .collect();
        if defs.is_empty() {
            unknown.push(iface.clone());
            continue;
        }
        for def in defs {
            for action in &def.actions {
                prefs.insert(action.clone(), plugin.clone());
            }
        }
    }
    for (action, plugin) in &cfg.action_providers {
        prefs.insert(action.clone(), plugin.clone());
    }
    (prefs, unknown)
}

pub fn load_config(path: &str) -> anyhow::Result<Config> {
    let content = std::fs::read_to_string(path)?;
    let mut config: Config = serde_yaml::from_str(&content)?;
    config.config_file = Some(path.to_string());
    config.plugins_dir = Some(resolve_plugins_dir(path, config.plugins_dir.as_deref()));
    merge_plugin_dropins(&mut config)?;
    clamp_invalid_numerics(&mut config);
    Ok(config)
}

/// Resolve the drop-in plugin dir: an explicit `plugins_dir` config key wins,
/// otherwise `<config dir>/plugins.d`. Shared by `load_config` (boot + SIGHUP)
/// and the CLI (`vyn plugin install` must write to the same place the kernel
/// reads from).
pub fn resolve_plugins_dir(config_path: &str, explicit: Option<&Path>) -> PathBuf {
    explicit.map(Path::to_path_buf).unwrap_or_else(|| {
        Path::new(config_path)
            .parent()
            .map(|p| p.join("plugins.d"))
            .unwrap_or_else(|| PathBuf::from("plugins.d"))
    })
}

/// Glob `plugins_dir/*.yaml`, parse each as one `PluginDef`, and append to
/// `config.plugins` in filename-sort order. A duplicate `id` — across drop-in
/// files or clashing with an inline `plugins:` entry — is a boot error: the
/// operator must not silently get one of the two definitions ignored.
fn merge_plugin_dropins(config: &mut Config) -> anyhow::Result<()> {
    let dir = config
        .plugins_dir
        .as_ref()
        .expect("plugins_dir resolved by load_config");
    if !dir.is_dir() {
        return Ok(()); // no drop-ins yet — nothing to merge
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "yaml" || e == "yml"))
        .collect();
    files.sort(); // filename sort = deterministic merge order (R10-01)
    for file in files {
        let content = std::fs::read_to_string(&file)?;
        let plugin: PluginDef = serde_yaml::from_str(&content)
            .map_err(|e| anyhow::anyhow!("{}: {}", file.display(), e))?;
        if config.plugins.iter().any(|p| p.id == plugin.id) {
            anyhow::bail!(
                "duplicate plugin id '{}': defined both in {} and in an inline `plugins:` entry or another drop-in file",
                plugin.id,
                file.display()
            );
        }
        config.plugins.push(plugin);
    }
    Ok(())
}

/// Zero is never a valid value for these fields — a hand-edited config that
/// ships `0` (or a legacy config that relied on "0 = default") would otherwise
/// silently disable the IPC channel / watchdog. Clamp to the defaults with a
/// warning instead of failing the whole load (N3).
fn clamp_invalid_numerics(config: &mut Config) {
    if config.router_channel_capacity == 0 {
        let d = default_router_channel_capacity();
        warn!("router_channel_capacity: 0 is invalid, clamping to default ({d})");
        config.router_channel_capacity = d;
    }
    if config.max_connections == 0 {
        let d = default_max_connections();
        warn!("max_connections: 0 is invalid, clamping to default ({d})");
        config.max_connections = d;
    }
    if config.watchdog_interval_secs == 0 {
        let d = default_watchdog_interval();
        warn!("watchdog_interval_secs: 0 is invalid, clamping to default ({d})");
        config.watchdog_interval_secs = d;
    }
    if config.watchdog_timeout_secs == 0 {
        let d = default_watchdog_timeout();
        warn!("watchdog_timeout_secs: 0 is invalid, clamping to default ({d})");
        config.watchdog_timeout_secs = d;
    }
    if let Some(b) = config.bridge.as_mut() {
        if b.keepalive_secs == 0 {
            let d = default_bridge_keepalive();
            warn!("bridge.keepalive_secs: 0 is invalid, clamping to default ({d})");
            b.keepalive_secs = d;
        }
    }
    if config.max_ws_connections == 0 {
        let d = default_max_ws_connections();
        warn!("max_ws_connections: 0 is invalid, clamping to default ({d})");
        config.max_ws_connections = d;
    }
    if config.max_archive_bytes == 0 {
        let d = default_max_archive_bytes();
        warn!("max_archive_bytes: 0 is invalid, clamping to default ({d})");
        config.max_archive_bytes = d;
    }
}

/// Stable device identifier for the client role: explicit `device_id` config
/// wins, else `$HOSTNAME` (systemd sets it), else "unknown".
pub fn resolve_device_id(config: &Config) -> String {
    config
        .device_id
        .clone()
        .unwrap_or_else(|| std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string()))
}

/// Where the kernel auto-generates TLS material when none is configured
/// (D-07): `<private dir>/vyn-tls/` — same per-user private location as
/// the pid/log files (never the shared /tmp, AUDIT M-09).
pub fn default_tls_dir() -> Option<PathBuf> {
    vynkor_wire::socket::default_private_dir().map(|d| d.join("vyn-tls"))
}

/// The certificate a local `vyn` client must trust when TLS is on: the
/// operator-provided one, else the auto-generated self-signed cert.
pub fn effective_tls_cert_path(config: &Config) -> Option<PathBuf> {
    if !config.tls {
        return None;
    }
    if let Some(cert) = &config.tls_cert_path {
        return Some(cert.clone());
    }
    default_tls_dir().map(|d| d.join("cert.pem"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_socket_path_uses_xdg_runtime_dir() {
        temp_env::with_var("XDG_RUNTIME_DIR", Some("/run/user/1000"), || {
            let path = default_socket_path();
            assert_eq!(path, "/run/user/1000/vyn.sock");
        });
    }

    #[test]
    fn default_socket_path_never_falls_back_to_shared_tmp() {
        temp_env::with_var_unset("XDG_RUNTIME_DIR", || {
            let path = default_socket_path();
            assert_ne!(
                path, "/tmp/vyn.sock",
                "must not default into world-writable shared /tmp (BUG-006)"
            );
            // Must land in a per-user location: either the kernel-provided
            // /run/user/<uid>, or a private 0o700 dir under $HOME.
            assert!(
                path.starts_with("/run/user/") || path.contains("/.local/state/vyn/"),
                "expected a per-user private socket dir, got {path}"
            );
        });
    }

    #[test]
    fn default_pid_and_log_paths_never_land_in_shared_tmp() {
        temp_env::with_var("XDG_RUNTIME_DIR", Some("/run/user/1000"), || {
            let pid = default_pid_path();
            let log = default_log_path();

            assert_eq!(pid, PathBuf::from("/run/user/1000/vyn.pid"));
            assert_eq!(log, PathBuf::from("/run/user/1000/vyn.log"));
            assert!(
                !pid.starts_with("/tmp"),
                "pid file must not default into /tmp (AUDIT M-09)"
            );
            assert!(
                !log.starts_with("/tmp"),
                "log file must not default into /tmp (AUDIT M-09)"
            );
        });
    }

    #[test]
    fn default_data_dir_is_persistent_xdg_data_home() {
        temp_env::with_vars(
            [
                ("XDG_DATA_HOME", Some("/home/u/.data")),
                ("XDG_RUNTIME_DIR", Some("/run/user/1000")),
            ],
            || assert_eq!(default_data_dir(), PathBuf::from("/home/u/.data/vyn/data")),
        );
    }

    #[test]
    fn default_data_dir_falls_back_to_home_local_share() {
        temp_env::with_vars(
            [
                ("XDG_DATA_HOME", None),
                ("HOME", Some("/home/u")),
                ("XDG_RUNTIME_DIR", Some("/run/user/1000")),
            ],
            || {
                let path = default_data_dir();
                assert_eq!(path, PathBuf::from("/home/u/.local/share/vyn/data"));
                assert!(!path.starts_with("/tmp"), "AUDIT S2");
                assert!(
                    !path.starts_with("/run/user"),
                    "FND-07: runtime dir is a tmpfs"
                );
            },
        );
    }

    fn write_minimal_config(dir: &tempfile::TempDir, extras: &str) -> String {
        let path = dir.path().join("config.yaml");
        let yaml = format!("port: 8000\nlog_level: info\ndata_dir: /tmp/vynkor-test\n{extras}");
        std::fs::write(&path, yaml).unwrap();
        path.display().to_string()
    }

    // Zero would silently disable the IPC channel / watchdog — load_config must
    // clamp it back to the documented defaults (N3).
    #[test]
    fn transports_yaml_parses_direct_and_relay() {
        let yaml = "transports:\n  - kind: direct\n    url: https://h:1\n    ca_cert_path: /x/c.pem\n  - kind: relay\n    url: wss://r.example/ws\n    key: k1\n  - kind: direct\n    url: http://h:2\n";
        let b: BridgeConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(
            b.transports,
            vec![
                TransportConfig::Direct {
                    url: "https://h:1".into(),
                    ca_cert_path: Some("/x/c.pem".into())
                },
                TransportConfig::Relay {
                    url: "wss://r.example/ws".into(),
                    key: Some("k1".into())
                },
                TransportConfig::Direct {
                    url: "http://h:2".into(),
                    ca_cert_path: None
                },
            ]
        );
    }

    #[test]
    fn host_url_only_config_unchanged() {
        let b: BridgeConfig =
            serde_yaml::from_str("host_url: https://h:1\nca_cert_path: /x/c.pem\n").unwrap();
        assert!(b.transports.is_empty());
        assert_eq!(
            b.effective_transports(),
            vec![TransportConfig::Direct {
                url: "https://h:1".into(),
                ca_cert_path: Some("/x/c.pem".into())
            }]
        );
    }

    #[test]
    fn bridge_keepalive_defaults_to_15_and_clamps_zero() {
        let dir = tempfile::tempdir().unwrap();
        let body = |extra: &str| {
            format!("role: client\nbridge:\n  host_url: http://h:1\n  mirror: [a]\n{extra}")
        };
        let path = write_minimal_config(&dir, &body(""));
        assert_eq!(
            load_config(&path).unwrap().bridge.unwrap().keepalive_secs,
            15
        );
        let path = write_minimal_config(&dir, &body("  keepalive_secs: 0\n"));
        assert_eq!(
            load_config(&path).unwrap().bridge.unwrap().keepalive_secs,
            15
        );
        let path = write_minimal_config(&dir, &body("  keepalive_secs: 4\n"));
        assert_eq!(
            load_config(&path).unwrap().bridge.unwrap().keepalive_secs,
            4
        );
    }

    #[test]
    fn load_config_clamps_zero_numerics_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(
            &dir,
            "router_channel_capacity: 0\n\
             max_connections: 0\n\
             watchdog_interval_secs: 0\n\
             watchdog_timeout_secs: 0\n\
             max_ws_connections: 0\n\
             max_archive_bytes: 0\n",
        );
        let config = load_config(&path).unwrap();
        assert_eq!(
            config.router_channel_capacity,
            default_router_channel_capacity()
        );
        assert_eq!(config.max_connections, default_max_connections());
        assert_eq!(config.watchdog_interval_secs, default_watchdog_interval());
        assert_eq!(config.watchdog_timeout_secs, default_watchdog_timeout());
        assert_eq!(config.max_ws_connections, default_max_ws_connections());
        assert_eq!(config.max_archive_bytes, default_max_archive_bytes());
    }

    // Sane non-zero values must pass through untouched.
    #[test]
    fn load_config_preserves_sane_numerics() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(
            &dir,
            "router_channel_capacity: 2048\n\
             max_connections: 4096\n\
             watchdog_interval_secs: 60\n\
             watchdog_timeout_secs: 15\n",
        );
        let config = load_config(&path).unwrap();
        assert_eq!(config.router_channel_capacity, 2048);
        assert_eq!(config.max_connections, 4096);
        assert_eq!(config.watchdog_interval_secs, 60);
        assert_eq!(config.watchdog_timeout_secs, 15);
    }

    // marketplace keys are vynm's now but share this file — kernel must
    // keep loading configs that still set them
    #[test]
    fn load_config_ignores_vynm_registry_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(
            &dir,
            "registry_url: https://registry.example.internal/registry.json\n\
             marketplace_public_key: 00\n\
             registry_cache_ttl_secs: 3600\n",
        );
        assert!(load_config(&path).is_ok());
    }

    fn write_dropin(dir: &std::path::Path, filename: &str, id: &str) {
        std::fs::create_dir_all(dir.join("plugins.d")).unwrap();
        std::fs::write(
            dir.join("plugins.d").join(filename),
            format!("id: {id}\nbinary: /x/{id}\nrestart: on-failure\n"),
        )
        .unwrap();
    }

    // drop-in files merge into plugins in filename-sort order, after the
    // inline `plugins:` list
    #[test]
    fn load_config_merges_dropin_files_in_filename_order() {
        let dir = tempfile::tempdir().unwrap();
        write_dropin(dir.path(), "b.yaml", "bravo");
        write_dropin(dir.path(), "a.yaml", "alpha");
        let path = write_minimal_config(&dir, "plugins:\n  - id: inline\n    binary: /x/inline\n");
        let config = load_config(&path).unwrap();
        let ids: Vec<_> = config.plugins.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, ["inline", "alpha", "bravo"]);
    }

    // a disabled drop-in (<slug>.yaml.disabled, R10-04) is not globbed — the
    // plugin stays installed but is skipped at boot and on SIGHUP reload
    #[test]
    fn load_config_skips_disabled_dropin() {
        let dir = tempfile::tempdir().unwrap();
        write_dropin(dir.path(), "a.yaml", "alpha");
        let path = write_minimal_config(&dir, "");

        let config = load_config(&path).unwrap();
        assert_eq!(config.plugins.len(), 1);

        std::fs::rename(
            dir.path().join("plugins.d/a.yaml"),
            dir.path().join("plugins.d/a.yaml.disabled"),
        )
        .unwrap();
        let config = load_config(&path).unwrap();
        assert!(
            config.plugins.is_empty(),
            "disabled drop-in must not merge into plugins"
        );
    }

    // default plugins_dir resolves to <config dir>/plugins.d
    #[test]
    fn load_config_default_plugins_dir_is_config_dir_plugins_d() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(&dir, "");
        let config = load_config(&path).unwrap();
        assert_eq!(config.plugins_dir.unwrap(), dir.path().join("plugins.d"));
    }

    // explicit plugins_dir config key wins over the default
    #[test]
    fn load_config_honors_explicit_plugins_dir() {
        let dir = tempfile::tempdir().unwrap();
        let custom = tempfile::tempdir().unwrap();
        std::fs::write(
            custom.path().join("x.yaml"),
            "id: custom\nbinary: /x/custom\nrestart: on-failure\n",
        )
        .unwrap();
        let path =
            write_minimal_config(&dir, &format!("plugins_dir: {}\n", custom.path().display()));
        let config = load_config(&path).unwrap();
        assert_eq!(config.plugins_dir.unwrap(), custom.path());
        assert_eq!(config.plugins.len(), 1);
        assert_eq!(config.plugins[0].id, "custom");
    }

    // duplicate id between a drop-in and the inline list fails boot loudly
    #[test]
    fn load_config_duplicate_id_across_inline_and_dropin_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_dropin(dir.path(), "a.yaml", "dup");
        let path = write_minimal_config(&dir, "plugins:\n  - id: dup\n    binary: /x/dup\n");
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("duplicate plugin id 'dup'"), "got: {err}");
    }

    // duplicate id across two drop-in files fails boot loudly
    #[test]
    fn load_config_duplicate_id_across_dropin_files_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_dropin(dir.path(), "a.yaml", "dup");
        write_dropin(dir.path(), "b.yaml", "dup");
        let path = write_minimal_config(&dir, "");
        let err = load_config(&path).unwrap_err().to_string();
        assert!(err.contains("duplicate plugin id 'dup'"), "got: {err}");
    }

    // missing plugins.d dir is not an error — fresh installs have no drop-ins
    #[test]
    fn load_config_missing_plugins_dir_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(&dir, "");
        let config = load_config(&path).unwrap();
        assert!(config.plugins.is_empty());
    }

    // all PluginDef fields survive the drop-in round-trip — a drop-in file is
    // not a reduced schema, it is the full per-plugin config surface
    #[test]
    fn load_config_dropin_roundtrips_full_plugindef() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("plugins.d")).unwrap();
        std::fs::write(
            dir.path().join("plugins.d").join("full.yaml"),
            "id: full\n\
             binary: /x/full\n\
             restart: always\n\
             max_restarts: 9\n\
             args: [--flag]\n\
             env: [A=B, C=D]\n\
             sandbox: true\n\
             grace_seconds: 7\n\
             max_procs: 128\n\
             max_vmem_mb: 256\n\
             permissions: [storage]\n\
             max_fs_access: read-only\n\
             readonly_paths: [/usr/share/foo]\n\
             writable_paths: [/var/lib/vyn/foo]\n",
        )
        .unwrap();
        let path = write_minimal_config(&dir, "");

        let config = load_config(&path).unwrap();
        let p = &config.plugins[0];
        assert_eq!(p.id, "full");
        assert_eq!(p.restart, "always");
        assert_eq!(p.max_restarts, 9);
        assert_eq!(p.args, ["--flag"]);
        assert_eq!(p.env, ["A=B", "C=D"]);
        assert!(p.sandbox);
        assert_eq!(p.grace_seconds, 7);
        assert_eq!(p.max_procs, Some(128));
        assert_eq!(p.max_vmem_mb, Some(256));
        assert_eq!(p.permissions, ["storage"]);
        assert_eq!(p.max_fs_access.as_deref(), Some("read-only"));
        assert_eq!(p.readonly_paths, [PathBuf::from("/usr/share/foo")]);
        assert_eq!(p.writable_paths, [PathBuf::from("/var/lib/vyn/foo")]);
    }

    #[test]
    fn load_config_defaults_to_host_role() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(&dir, "");
        let config = load_config(&path).unwrap();
        assert_eq!(config.role, Role::Host);
        assert!(config.bridge.is_none());
    }

    #[test]
    fn load_config_parses_client_role_with_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(
            &dir,
            "role: client\ndevice_id: laptop-7\nbridge:\n  host_url: https://hub.example.com\n  token: abc.def.ghi\n  secret: host-jwt-secret\n  mirror: [stt, kairo]\n",
        );
        let config = load_config(&path).unwrap();
        assert_eq!(config.role, Role::Client);
        assert_eq!(config.device_id.as_deref(), Some("laptop-7"));
        let bridge = config.bridge.unwrap();
        assert_eq!(bridge.host_url, "https://hub.example.com");
        assert_eq!(bridge.token.as_deref(), Some("abc.def.ghi"));
        assert_eq!(bridge.secret.as_deref(), Some("host-jwt-secret"));
        assert_eq!(bridge.mirror, ["stt", "kairo"]);
    }

    #[test]
    fn load_config_rejects_unknown_role() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(&dir, "role: satellite\n");
        assert!(load_config(&path).is_err());
    }

    #[test]
    fn resolve_device_id_priority() {
        let mut config = Config {
            device_id: Some("named".into()),
            ..Default::default()
        };
        assert_eq!(resolve_device_id(&config), "named");

        config.device_id = None;
        temp_env::with_var("HOSTNAME", Some("box-1"), || {
            assert_eq!(resolve_device_id(&config), "box-1");
        });
        temp_env::with_var_unset("HOSTNAME", || {
            assert_eq!(resolve_device_id(&config), "unknown");
        });
    }

    // D-07: the network path is TLS by default — only an explicit tls: false
    // serves plain HTTP
    #[test]
    fn tls_defaults_to_on() {
        assert!(Config::default().tls, "tls must default to on (D-07)");

        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(&dir, "");
        assert!(load_config(&path).unwrap().tls);

        let path = write_minimal_config(&dir, "tls: false\n");
        assert!(!load_config(&path).unwrap().tls);
    }

    #[test]
    fn jwt_audience_bind_and_ws_register_timeout_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(
            &dir,
            "tls: false\njwt_audience: myhub\nbind: 0.0.0.0\nws_register_timeout_secs: 5\n",
        );
        let config = load_config(&path).unwrap();
        assert_eq!(config.jwt_audience.as_deref(), Some("myhub"));
        assert_eq!(config.bind.as_deref(), Some("0.0.0.0"));
        assert_eq!(config.ws_register_timeout_secs, 5);
    }

    #[test]
    fn ws_register_timeout_defaults_to_10_secs() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_minimal_config(&dir, "tls: false\n");
        assert_eq!(load_config(&path).unwrap().ws_register_timeout_secs, 10);
    }

    #[test]
    fn effective_tls_cert_path_prefers_configured_over_generated() {
        let configured = Config {
            tls: true,
            tls_cert_path: Some(PathBuf::from("/etc/vyn/cert.pem")),
            ..Default::default()
        };
        assert_eq!(
            effective_tls_cert_path(&configured),
            Some(PathBuf::from("/etc/vyn/cert.pem"))
        );

        // tls off → no cert to trust
        let off = Config {
            tls: false,
            ..Default::default()
        };
        assert_eq!(effective_tls_cert_path(&off), None);

        // tls on, no cert configured → the auto-generated path under the
        // private dir (probed with a temp XDG_RUNTIME_DIR)
        let auto = Config {
            tls: true,
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        temp_env::with_var("XDG_RUNTIME_DIR", Some(dir.path()), || {
            assert_eq!(
                effective_tls_cert_path(&auto),
                Some(dir.path().join("vyn-tls/cert.pem"))
            );
        });
    }
}
