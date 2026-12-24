//! Why a plugin the user did not stop is not running.

use nix::sys::signal::Signal;
use serde::Serialize;
use std::process::ExitStatus;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PluginFailure {
    /// one English line; clients that translate use the fields below
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// unix seconds
    pub at: u64,
}

impl PluginFailure {
    /// it never ran: refused by the loader, or the spawn failed
    pub fn not_started(message: String) -> Self {
        Self {
            message,
            exit_code: None,
            signal: None,
            at: now_secs(),
        }
    }

    /// None when the process ended well. The sandbox shim reports a plugin
    /// killed by a signal as `128 + signal`, like a shell.
    pub fn from_exit(status: &std::io::Result<ExitStatus>, sandboxed: bool) -> Option<Self> {
        use std::os::unix::process::ExitStatusExt;
        let status = match status {
            Ok(s) if s.success() => return None,
            Ok(s) => s,
            Err(e) => return Some(Self::not_started(format!("lost track of the process: {e}"))),
        };
        let (exit_code, signal) = match (status.code(), status.signal()) {
            (Some(code), _) if sandboxed && Signal::try_from(code - 128).is_ok() => {
                (None, Some(code - 128))
            }
            other => other,
        };
        let message = match (exit_code, signal) {
            (Some(code), _) => format!("exited with code {code}"),
            (None, Some(sig)) => match Signal::try_from(sig) {
                Ok(name) => format!("killed by {name}"),
                Err(_) => format!("killed by signal {sig}"),
            },
            (None, None) => "ended abnormally".to_string(),
        };
        Some(Self {
            message,
            exit_code,
            signal,
            at: now_secs(),
        })
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn exit(code: i32, sandboxed: bool) -> Option<PluginFailure> {
        PluginFailure::from_exit(&Ok(ExitStatus::from_raw(code << 8)), sandboxed)
    }

    #[test]
    fn a_good_exit_is_no_failure() {
        assert_eq!(exit(0, false), None);
        assert_eq!(exit(0, true), None);
    }

    #[test]
    fn the_shims_code_is_read_as_a_signal_only_for_sandboxed_plugins() {
        let f = exit(139, true).unwrap();
        assert_eq!((f.exit_code, f.signal), (None, Some(11)));
        assert_eq!(f.message, "killed by SIGSEGV");
        let f = exit(139, false).unwrap();
        assert_eq!((f.exit_code, f.signal), (Some(139), None));
        let f = exit(1, true).unwrap();
        assert_eq!((f.exit_code, f.signal), (Some(1), None));
    }
}
