//! Dormant `materialize_skill_scripts`, composed only when the host binds a home root and
//! the shared child owner. Python: `mcp_proxy/tools/skills/materialize_skill_scripts.py`
//! over `skills/materialization.py`.

use std::path::PathBuf;
use std::sync::Arc;

use crate::registry::Registry;
use crate::runtime::ChildRunner;

/// What the gateway's tool family holds: one materializer, whatever runner it was built with.
pub trait ScriptMaterialization: Send + Sync {}

/// Publishes a skill's scripts under `home` and prepares their runtime through `runner`.
pub struct ScriptMaterializer<R> {
    _registry: Arc<Registry>,
    _home: PathBuf,
    _runner: R,
}

impl<R: ChildRunner + Send + Sync + 'static> ScriptMaterializer<R> {
    /// `home` is the host's Gobby home; generations go under its `cache/skill-scripts`.
    pub fn new(registry: Arc<Registry>, home: PathBuf, runner: R) -> Self {
        Self {
            _registry: registry,
            _home: home,
            _runner: runner,
        }
    }
}

impl<R: ChildRunner + Send + Sync + 'static> ScriptMaterialization for ScriptMaterializer<R> {}
