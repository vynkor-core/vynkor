//! The plugins the user stopped, kept in `<data_dir>/stopped-plugins.json` so
//! that a kernel restart or a config reload does not start them again.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use tracing::warn;

const FILE: &str = "stopped-plugins.json";

/// Without a data dir (tests) the list lives in memory only.
#[derive(Default)]
pub struct StoppedPlugins {
    path: Option<PathBuf>,
    ids: Mutex<BTreeSet<String>>,
}

impl StoppedPlugins {
    /// A missing file is an empty list; so is a damaged one, with a warning:
    /// starting a plugin too many beats not starting the kernel.
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(FILE);
        let ids = match std::fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|e| {
                warn!(path = %path.display(), error = %e, "list of stopped plugins is damaged, ignoring it");
                BTreeSet::new()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(e) => {
                warn!(path = %path.display(), error = %e, "cannot read the list of stopped plugins");
                BTreeSet::new()
            }
        };
        Self {
            path: Some(path),
            ids: Mutex::new(ids),
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.lock().contains(id)
    }

    pub fn insert(&self, id: &str) {
        let mut ids = self.lock();
        if ids.insert(id.to_string()) {
            self.save(&ids);
        }
    }

    pub fn remove(&self, id: &str) {
        let mut ids = self.lock();
        if ids.remove(id) {
            self.save(&ids);
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.ids.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Called with the lock held, so two writers cannot swap their results.
    /// A failure costs only the memory of this change, not the change itself.
    fn save(&self, ids: &BTreeSet<String>) {
        let Some(path) = &self.path else { return };
        let write = || -> std::io::Result<()> {
            let dir = path.parent().unwrap_or(Path::new("."));
            std::fs::create_dir_all(dir)?;
            let tmp = path.with_extension("json.tmp");
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(&serde_json::to_vec(ids)?)?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        };
        if let Err(e) = write() {
            warn!(path = %path.display(), error = %e, "cannot save the list of stopped plugins; it is lost on restart");
        }
    }
}
