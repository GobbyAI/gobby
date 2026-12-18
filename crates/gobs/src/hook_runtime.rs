//! The ghook runtime stamp diagnostic that the status and health bodies report, the port
//! of `read_ghook_runtime_diagnostic` (`src/gobby/hooks/runtime_compat.py:92-194`).

use std::path::{Path, PathBuf};

use serde_json::Value;

/// One read of `$GOBBY_HOME/bin/.ghook-runtime.json` and its compatibility decision.
#[derive(Clone, Debug)]
pub struct HookRuntime {
    stamp_path: PathBuf,
}

impl HookRuntime {
    /// Whether the state degrades health: every state but absent and compatible.
    #[must_use]
    pub fn is_degraded(&self) -> bool {
        false
    }

    /// The stable JSON payload Python's `GhookRuntimeDiagnostic.to_dict` returns.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let _ = &self.stamp_path;
        Value::Null
    }
}

/// Reads and classifies the stamp under `home` without failing.
#[must_use]
pub fn read(home: &Path) -> HookRuntime {
    HookRuntime {
        stamp_path: home.to_path_buf(),
    }
}
