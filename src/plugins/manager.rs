use std::path::Path;
use std::sync::Arc;

use crate::plugins::failure::PluginFailure;
use crate::plugins::registry::{PluginEntry, PluginRegistry};
use crate::plugins::stopped::StoppedPlugins;
use crate::plugins::supervisor::{PluginConfig, PluginProcess, PluginSupervisor};
use crate::utils::errors::VynkorError;

/// High-level plugin lifecycle API: combines supervisor (process control)
/// and registry (connection state) into one access point.
pub struct PluginManager {
    supervisor: Arc<PluginSupervisor>,
    registry: Arc<PluginRegistry>,
    stopped: StoppedPlugins,
}

impl PluginManager {
    pub fn new(supervisor: Arc<PluginSupervisor>, registry: Arc<PluginRegistry>) -> Self {
        Self {
            supervisor,
            registry,
            stopped: StoppedPlugins::default(),
        }
    }

    /// Remember the user's stops in `dir`; without it they last until exit.
    pub fn with_data_dir(mut self, dir: &Path) -> Self {
        self.stopped = StoppedPlugins::load(dir);
        self
    }

    pub fn list(&self) -> Vec<Arc<PluginEntry>> {
        self.registry.list()
    }

    pub fn registry(&self) -> &Arc<PluginRegistry> {
        &self.registry
    }

    pub fn get(&self, plugin_id: &str) -> Option<Arc<PluginEntry>> {
        self.registry.get(plugin_id)
    }

    pub async fn start(&self, config: PluginConfig) -> Result<PluginProcess, VynkorError> {
        self.supervisor.spawn_plugin(config).await
    }

    /// Stops the supervised OS process and removes the IPC registration.
    /// Returns the supervisor error if the process couldn't be stopped, but
    /// always unregisters the plugin from the registry regardless.
    pub async fn stop(&self, plugin_id: &str) -> Result<(), VynkorError> {
        let result = self.supervisor.stop_plugin(plugin_id).await;
        self.registry.unregister(plugin_id);
        result
    }

    /// `stop`, asked for by the user: the plugin stays off across kernel
    /// restarts and reloads until `start_by_user`. A lazy plugin is not kept
    /// off: its next call wakes it, as before.
    pub async fn stop_by_user(&self, plugin_id: &str) -> Result<(), VynkorError> {
        self.stop(plugin_id).await?;
        if !self.registry.is_lazy(plugin_id) {
            self.stopped.insert(plugin_id);
        }
        Ok(())
    }

    /// `start`, asked for by the user. `events` are those its plugin.json
    /// declares: the loader subscribes only the plugins it starts itself.
    pub async fn start_by_user(
        &self,
        config: PluginConfig,
        events: Vec<String>,
    ) -> Result<PluginProcess, VynkorError> {
        let id = config.plugin_id.clone();
        self.stopped.remove(&id);
        let process = self.start(config).await?;
        self.supervisor.subscribe(&id, events);
        Ok(process)
    }

    pub fn is_stopped_by_user(&self, plugin_id: &str) -> bool {
        self.stopped.contains(plugin_id)
    }

    /// The plugin left the config: installed again, it starts afresh.
    pub fn forget(&self, plugin_id: &str) {
        self.stopped.remove(plugin_id);
        self.supervisor.clear_failure(plugin_id);
    }

    pub fn failure(&self, plugin_id: &str) -> Option<PluginFailure> {
        self.supervisor.failure(plugin_id)
    }

    /// The loader refused to start the plugin.
    pub fn record_failure(&self, plugin_id: &str, message: String) {
        self.supervisor.record_failure(plugin_id, message);
    }

    pub async fn restart(&self, plugin_id: &str) -> Result<(), VynkorError> {
        self.supervisor.restart_plugin(plugin_id).await
    }

    pub fn is_supervised(&self, plugin_id: &str) -> bool {
        self.supervisor.is_running(plugin_id)
    }

    pub fn is_connected(&self, plugin_id: &str) -> bool {
        self.registry.get(plugin_id).is_some()
    }

    pub async fn logs(&self, plugin_id: &str, n: usize) -> Vec<String> {
        self.supervisor.get_logs(plugin_id, n).await
    }
}
