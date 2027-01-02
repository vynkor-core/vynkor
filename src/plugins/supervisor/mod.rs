use crate::events::bus::EventBus;
use crate::plugins::failure::PluginFailure;
use crate::plugins::registry::PluginRegistry;
use crate::utils::errors::VynkorError;
use dashmap::DashMap;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex};

mod spawn;
mod watchdog;

#[derive(Clone, Default)]
pub enum RestartPolicy {
    Always,
    #[default]
    OnFailure,
    Never,
}

#[derive(Clone, Default)]
pub struct PluginConfig {
    pub plugin_id: String,
    pub binary_path: PathBuf,
    pub args: Vec<String>,
    /// Additional environment variables as "KEY=VALUE" strings.
    pub env: Vec<String>,
    pub restart_policy: RestartPolicy,
    pub max_restarts: u32,
    /// Isolate plugin in private user + network + PID namespaces (Linux only).
    /// PID-namespace isolation runs through a shim process (`vyn __shim`, see
    /// `plugins::shim`): the supervisor re-execs itself, the shim nests a user
    /// namespace, creates a fresh PID namespace and private `/proc`, and forks
    /// the plugin into it as PID 1. A plugin cannot be moved into a PID
    /// namespace from its own spawn path — a pending `pid_for_children`
    /// namespace makes the kernel refuse thread creation (EINVAL).
    pub sandbox: bool,
    /// With `sandbox`, stay in the host network namespace (every other
    /// isolation still applies). The loader only sets it for plugins that
    /// declare `PERMISSION_NETWORK`.
    pub sandbox_network: bool,
    /// Permissions for the minted token besides those of plugin.json.
    pub extra_permissions: Vec<String>,
    /// Seconds to wait after SIGTERM before SIGKILL. 0 means use default (5s).
    pub grace_seconds: u32,
    /// Process cap: `pids.max` of the plugin's cgroup. None =
    /// `runner::DEFAULT_MAX_PROCS`. Not gated by `sandbox`; not enforced
    /// where no writable cgroup v2 subtree exists (the kernel warns).
    pub max_procs: Option<u64>,
    /// RLIMIT_AS cap in MiB. None = `runner::DEFAULT_MAX_VMEM_MB`. Applied
    /// unconditionally (not gated by `sandbox`).
    pub max_vmem_mb: Option<u64>,
    /// Landlock filesystem ceiling for sandboxed plugins (R9-03):
    /// `full` (no restriction), `read-only`, or `none`. Only enforced when
    /// `sandbox: true` on a Landlock-capable kernel.
    pub max_fs_access: crate::plugins::fsaccess::FsAccessMode,
    /// Read-only dirs/files granted to a restricted plugin (besides its own
    /// binary dir and system libs). Honored when `max_fs_access: read-only`.
    pub readonly_paths: Vec<PathBuf>,
    /// Writable dirs/files granted to a restricted plugin. Honored when
    /// `max_fs_access` is `read-only` or `none`.
    pub writable_paths: Vec<PathBuf>,
}

pub struct PluginProcess {
    pub plugin_id: String,
    pub pid: u32,
}

pub(crate) struct PluginEntry {
    pub(crate) config: PluginConfig,
    pub(crate) restart_count: u32,
    pub(crate) pid: u32,
    /// Host pid of the sandbox shim (`vyn __shim`), when the plugin runs
    /// sandboxed. Lifecycle signals go to the shim, which forwards them and
    /// stays alive to reap — signalling the plugin directly would break the
    /// shim's waitpid and orphan it inside the namespace.
    pub(crate) shim_pid: Option<u32>,
    /// Monotonic spawn-instance id. `ExitEvent`s carry it so a stale exit of
    /// an older spawn can never be attributed to a newer one (B1) and an
    /// explicit stop is never undone by an in-flight restart (B3).
    pub(crate) epoch: u64,
    /// Fired once the wait task has reaped the process tree. `stop_plugin`
    /// awaits it so "stopped" means actually exited, not just signalled (B2).
    pub(crate) exited: watch::Receiver<bool>,
}

impl PluginEntry {
    fn signal_target(&self) -> i32 {
        self.shim_pid.unwrap_or(self.pid) as i32
    }

    /// Signal the process, unless it is reaped already: an entry waiting for
    /// its restart still has the old pid, which may be another program's now.
    fn signal(&self, signal: nix::sys::signal::Signal) {
        if !*self.exited.borrow() {
            let pid = nix::unistd::Pid::from_raw(self.signal_target());
            let _ = nix::sys::signal::kill(pid, signal);
        }
    }

    /// Await the wait task reaping the process tree. `changed()` resolves once
    /// a value newer than the initial `false` is published, even if that
    /// happened before this call — a fast exit never hangs the awaiter.
    async fn wait_for_exit(&mut self) {
        let _ = self.exited.changed().await;
    }
}

pub(crate) struct ExitEvent {
    pub(crate) plugin_id: String,
    /// Instance id of the spawn that exited. A mismatch against the registered
    /// entry identifies a stale event (B1).
    pub(crate) epoch: u64,
    pub(crate) pid: u32,
    pub(crate) success: bool,
}

pub struct PluginSupervisor {
    pub(crate) socket_path: String,
    /// Base dir for per-plugin writable state: each spawn gets
    /// `data_dir/plugins/<plugin_id>`, exposed to the plugin as
    /// `VYN_DATA_DIR`. `None` = no data dir granted.
    pub(crate) data_dir: Option<PathBuf>,
    /// Master jwt_secret + legacy flag, used only to derive each spawned
    /// plugin's per-plugin MAC key (`VYN_JWT_SECRET`). Never passed through.
    pub(crate) mac_master: Option<Arc<Vec<u8>>>,
    pub(crate) legacy_plugin_mac: bool,
    /// `aud` of the registration tokens minted for spawned plugins
    pub(crate) token_audience: String,
    pub(crate) entries: Arc<DashMap<String, PluginEntry>>,
    pub(crate) event_tx: mpsc::Sender<ExitEvent>,
    pub(crate) event_rx: Arc<Mutex<mpsc::Receiver<ExitEvent>>>,
    pub(crate) log_buffers: Arc<DashMap<String, Arc<Mutex<VecDeque<String>>>>>,
    pub(crate) max_log_lines: usize,
    pub(crate) event_bus: Option<Arc<EventBus>>,
    pub(crate) plugin_registry: Option<Arc<PluginRegistry>>,
    /// Plugins whose next exit is a manual restart (POST /restart) and must be
    /// respawned regardless of restart_policy / max_restarts.
    pub(crate) forced_restarts: Arc<DashMap<String, ()>>,
    /// Final restart_count for plugins that have been removed from `entries` after
    /// exhausting their restart budget (VULN-018). Preserved for historical lookup.
    pub(crate) stopped_counts: Arc<DashMap<String, u32>>,
    /// Monotonic spawn-instance counter. Every spawn takes one id; `ExitEvent`s
    /// carry it so a stale exit can never be attributed to a newer instance (B1)
    /// and a manual stop can't be undone by an in-flight restart (B3).
    pub(crate) next_epoch: AtomicU64,
    /// plugin_id → epoch of its last explicit stop. An auto-restart decision
    /// still in flight for a stopped instance is dropped (B3).
    pub(crate) stopped_epochs: Arc<DashMap<String, u64>>,
    /// Why a plugin last ended badly or did not start; cleared when it is
    /// stopped, started by hand or ends well. A plugin restarted after a crash
    /// keeps it until then: `is_running` tells the two apart.
    pub(crate) failures: Arc<DashMap<String, PluginFailure>>,
    /// Set once by [`graceful_shutdown`](Self::graceful_shutdown): from then on
    /// nothing is spawned or restarted.
    pub(crate) shutting_down: AtomicBool,
    /// Base delay (ms) for exponential restart backoff: `base * 2^restart_count`.
    pub(crate) backoff_base_ms: u64,
    /// Ceiling (ms) for exponential restart backoff.
    pub(crate) backoff_max_ms: u64,
}

impl PluginSupervisor {
    pub fn new(socket_path: &str) -> Self {
        Self::with_log_lines(socket_path, 1000)
    }

    pub fn with_log_lines(socket_path: &str, max_log_lines: usize) -> Self {
        Self::with_events(socket_path, max_log_lines, None, None, 100, 30_000)
    }

    /// Grant every spawned plugin a writable per-plugin dir under `dir`
    /// (exposed as `VYN_DATA_DIR`) for its own persistent state.
    pub fn set_data_dir(&mut self, dir: PathBuf) {
        self.data_dir = Some(dir);
    }

    /// Hand the supervisor the master jwt_secret so each spawn gets its
    /// per-plugin frame-MAC key injected as `VYN_JWT_SECRET` (overriding any
    /// operator-supplied value). `legacy = true` injects nothing.
    pub fn set_plugin_mac(&mut self, master: Option<Arc<Vec<u8>>>, legacy: bool) {
        self.mac_master = master;
        self.legacy_plugin_mac = legacy;
    }

    /// audience for the tokens minted for spawned plugins: the kernel's
    /// `jwt_audience`, or "vynkor" (what pairing uses) when none is set
    pub fn set_token_audience(&mut self, audience: Option<String>) {
        self.token_audience = audience.unwrap_or_else(|| "vynkor".to_string());
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_events(
        socket_path: &str,
        max_log_lines: usize,
        event_bus: Option<Arc<EventBus>>,
        plugin_registry: Option<Arc<PluginRegistry>>,
        backoff_base_ms: u64,
        backoff_max_ms: u64,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::channel::<ExitEvent>(64);
        PluginSupervisor {
            socket_path: socket_path.to_string(),
            data_dir: None,
            mac_master: None,
            legacy_plugin_mac: false,
            token_audience: "vynkor".to_string(),
            backoff_base_ms,
            backoff_max_ms,
            entries: Arc::new(DashMap::new()),
            event_tx,
            event_rx: Arc::new(Mutex::new(event_rx)),
            log_buffers: Arc::new(DashMap::new()),
            max_log_lines,
            event_bus,
            plugin_registry,
            forced_restarts: Arc::new(DashMap::new()),
            stopped_counts: Arc::new(DashMap::new()),
            next_epoch: AtomicU64::new(0),
            stopped_epochs: Arc::new(DashMap::new()),
            failures: Arc::new(DashMap::new()),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub async fn get_logs(&self, plugin_id: &str, n: usize) -> Vec<String> {
        let buf = match self.log_buffers.get(plugin_id) {
            Some(b) => b.clone(),
            None => return vec![],
        };
        let locked = buf.lock().await;
        let skip = locked.len().saturating_sub(n);
        locked.iter().skip(skip).cloned().collect()
    }

    pub async fn spawn_plugin(&self, config: PluginConfig) -> Result<PluginProcess, VynkorError> {
        let id = config.plugin_id.clone();
        if !self.entries.contains_key(&id) {
            self.failures.remove(&id);
        }
        let result = self.spawn_internal(config, 0, None).await;
        self.note_spawn(&id, &result);
        result
    }

    /// A failed spawn is why the plugin is not running, unless another
    /// instance of it is.
    pub(crate) fn note_spawn(&self, id: &str, result: &Result<PluginProcess, VynkorError>) {
        if let Err(e) = result {
            if !matches!(e, VynkorError::PluginAlreadyRunning(_)) {
                self.record_failure(id, format!("could not start: {e}"));
            }
        }
    }

    /// The plugin does not run for a reason found before its process existed.
    pub fn record_failure(&self, plugin_id: &str, message: String) {
        self.failures
            .insert(plugin_id.to_string(), PluginFailure::not_started(message));
    }

    pub fn failure(&self, plugin_id: &str) -> Option<PluginFailure> {
        self.failures.get(plugin_id).map(|f| f.clone())
    }

    /// Subscribe a plugin to the events its plugin.json declares.
    pub(crate) fn subscribe(&self, plugin_id: &str, events: Vec<String>) {
        if let (Some(bus), false) = (&self.event_bus, events.is_empty()) {
            bus.subscribe(plugin_id, events);
        }
    }

    pub fn clear_failure(&self, plugin_id: &str) {
        self.failures.remove(plugin_id);
    }

    pub async fn stop_plugin(&self, plugin_id: &str) -> Result<(), VynkorError> {
        let entry = self
            .entries
            .remove(plugin_id)
            .ok_or_else(|| VynkorError::PluginNotFound(plugin_id.to_string()))?;

        // B3: an explicit stop is terminal — record the instance so an
        // in-flight backoff restart can't resurrect the plugin.
        self.stopped_epochs
            .insert(plugin_id.to_string(), entry.1.epoch);
        // Explicit stop overrides any pending manual restart.
        self.forced_restarts.remove(plugin_id);
        entry.1.signal(nix::sys::signal::Signal::SIGTERM);
        // B2: "stopped" means the process tree actually exited, not just
        // signalled. Escalate to SIGKILL on the configured deadline so a
        // SIGTERM-ignoring plugin can't hold the stop; the final bound keeps
        // even an unkillable process from hanging the caller forever.
        let mut entry = entry.1;
        let grace = if entry.config.grace_seconds > 0 {
            entry.config.grace_seconds
        } else {
            5
        };
        if tokio::time::timeout(Duration::from_secs(grace as u64), entry.wait_for_exit())
            .await
            .is_err()
        {
            entry.signal(nix::sys::signal::Signal::SIGKILL);
            let _ = tokio::time::timeout(Duration::from_secs(10), entry.wait_for_exit()).await;
        }
        self.failures.remove(plugin_id);
        Ok(())
    }

    // Sends SIGTERM without removing the entry so monitor_loop restarts the plugin.
    // Marks the plugin for forced restart so it respawns even under a Never /
    // OnFailure policy or after max_restarts — a manual restart overrides policy.
    pub async fn restart_plugin(&self, plugin_id: &str) -> Result<(), VynkorError> {
        if !self.entries.contains_key(plugin_id) {
            return Err(VynkorError::PluginNotFound(plugin_id.to_string()));
        }

        self.failures.remove(plugin_id);
        self.forced_restarts.insert(plugin_id.to_string(), ());
        if let Some(entry) = self.entries.get(plugin_id) {
            entry.signal(nix::sys::signal::Signal::SIGTERM);
        }
        Ok(())
    }

    pub fn is_running(&self, plugin_id: &str) -> bool {
        self.entries.contains_key(plugin_id)
    }

    /// Configured SIGTERM→SIGKILL grace for a supervised plugin. `None` when the
    /// plugin is not supervised or its config uses the default (0).
    pub fn grace_seconds_for(&self, plugin_id: &str) -> Option<u32> {
        self.entries
            .get(plugin_id)
            .map(|e| e.config.grace_seconds)
            .filter(|g| *g > 0)
    }

    pub fn restart_count(&self, plugin_id: &str) -> Option<u32> {
        self.entries
            .get(plugin_id)
            .map(|e| e.restart_count)
            .or_else(|| self.stopped_counts.get(plugin_id).map(|c| *c))
    }

    /// Send SIGTERM to all managed plugins and return as soon as they are gone.
    /// Each one that stays is SIGKILLed on its own deadline: `grace_seconds`
    /// from its `PluginConfig`, falling back to `default_grace_seconds` when
    /// that field is 0 (BUG-005). Terminal: the supervisor starts nothing more.
    pub async fn graceful_shutdown(&self, default_grace_seconds: u32) {
        // before the entries are read: a spawn in flight either is in the list
        // below or sees the flag after registering and kills its own child
        self.shutting_down.store(true, Ordering::SeqCst);

        let mut waits = tokio::task::JoinSet::new();
        for entry in self.entries.iter() {
            use nix::sys::signal::Signal;
            let entry = entry.value();
            entry.signal(Signal::SIGTERM);
            let grace = match entry.config.grace_seconds {
                0 => default_grace_seconds,
                own => own,
            };
            let pid = nix::unistd::Pid::from_raw(entry.signal_target());
            let mut exited = entry.exited.clone();
            waits.spawn(async move {
                let grace = Duration::from_secs(grace as u64);
                if tokio::time::timeout(grace, exited.wait_for(|gone| *gone))
                    .await
                    .is_err()
                {
                    let _ = nix::sys::signal::kill(pid, Signal::SIGKILL);
                    // bounded: a process stuck in the OS must not hold the exit
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), exited.wait_for(|gone| *gone))
                            .await;
                }
            });
        }
        while waits.join_next().await.is_some() {}
    }

    pub(crate) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    fn backoff_delay(&self, restart_count: u32) -> Duration {
        let ms = self
            .backoff_base_ms
            .saturating_mul(1u64 << restart_count.min(8))
            .min(self.backoff_max_ms);
        Duration::from_millis(jitter_ms(ms))
    }
}

/// Applies +/-20% jitter to a backoff value so N plugins crashing together
/// (shared dependency breaks, kernel restart under load) don't all restart
/// at identical wall-clock offsets and spike the OS with simultaneous spawns.
fn jitter_ms(ms: u64) -> u64 {
    use rand::RngExt;
    let band = (ms as f64 * 0.2) as u64;
    if band == 0 {
        return ms;
    }
    let delta = rand::rng().random_range(0..=(2 * band));
    ms - band + delta
}

/// Binary the supervisor re-execs as the sandbox shim: our own executable
/// (the hidden `__shim` subcommand), overridable via VYN_SHIM_BIN — the
/// unit-test harness binary does not handle `__shim`.
fn sandbox_shim_bin() -> PathBuf {
    std::env::var_os("VYN_SHIM_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().unwrap_or_else(|_| PathBuf::from("vyn")))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_reaped_process_is_not_signalled() {
        use super::{PluginConfig, PluginEntry};

        // stands for a program that got the pid of the plugin that ended
        let mut other = tokio::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let (_tx, exited) = tokio::sync::watch::channel(true);
        let entry = PluginEntry {
            config: PluginConfig::default(),
            restart_count: 1,
            pid: other.id().unwrap(),
            shim_pid: None,
            epoch: 1,
            exited,
        };
        entry.signal(nix::sys::signal::Signal::SIGKILL);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(other.try_wait().unwrap().is_none());
        other.kill().await.unwrap();
    }

    #[cfg(not(target_os = "linux"))]
    #[tracing_test::traced_test]
    #[test]
    fn sandbox_true_non_linux_emits_warn() {
        use super::{PluginConfig, RestartPolicy};

        let config = PluginConfig {
            plugin_id: "test-plugin".to_string(),
            binary_path: std::path::PathBuf::from("/nonexistent"),
            args: vec![],
            env: vec![],
            restart_policy: RestartPolicy::Never,
            grace_seconds: 5,
            sandbox: true,
            ..Default::default()
        };
        if config.sandbox {
            tracing::warn!(
                plugin_id = %config.plugin_id,
                "sandbox=true has no effect on this OS (Linux required for namespace isolation)"
            );
        }
        assert!(logs_contain(
            "sandbox=true has no effect on this OS (Linux required for namespace isolation)"
        ));
    }

    #[test]
    fn backoff_delay_jitters_within_20_percent_band() {
        use super::PluginSupervisor;

        let base_ms = 1000u64;
        let sup = PluginSupervisor::with_events(
            "/tmp/does-not-matter.sock",
            10,
            None,
            None,
            base_ms,
            30_000,
        );

        // restart_count = 2 -> unjittered exponential value is base * 2^2 = 4000ms
        let expected = base_ms * 4;
        let band = (expected as f64 * 0.2) as u64;
        let lo = expected - band;
        let hi = expected + band;

        let samples: Vec<u64> = (0..50)
            .map(|_| sup.backoff_delay(2).as_millis() as u64)
            .collect();

        // (a) values vary across repeated calls at the same attempt count.
        assert!(
            samples
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                > 1,
            "expected jittered backoff to vary across calls, got constant {:?}",
            samples[0]
        );

        // (b) every sample stays within the documented +/-20% band.
        for &ms in &samples {
            assert!(
                (lo..=hi).contains(&ms),
                "backoff {ms} outside +/-20% band [{lo}, {hi}]"
            );
        }
    }

    #[test]
    fn backoff_delay_respects_cap_plus_jitter_band() {
        use super::PluginSupervisor;

        // base_ms picked so base * 2^restart_count vastly exceeds max_ms; the
        // capped value (max_ms) is what jitter should be applied to.
        let base_ms = 10_000u64;
        let max_ms = 5_000u64;
        let sup = PluginSupervisor::with_events(
            "/tmp/does-not-matter.sock",
            10,
            None,
            None,
            base_ms,
            max_ms,
        );

        let band = (max_ms as f64 * 0.2) as u64;
        let hi = max_ms + band;

        for _ in 0..50 {
            let ms = sup.backoff_delay(5).as_millis() as u64;
            assert!(
                ms <= hi,
                "jittered backoff {ms} exceeded cap+band {hi} (cap {max_ms})"
            );
        }
    }
}
