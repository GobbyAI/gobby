//! The trusted command rewrite a `proxy_hook` rule effect defers (proxy_hooks.py:246-438). It
//! stays dormant: activation binds it into the rule pass.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::lifecycle::{ProxyHooks, ProxyResult};
use gobby_workflows::engine::pass::DeferredProxyHook;
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value};

#[cfg(test)]
#[path = "proxy_hooks_tests.rs"]
mod tests;

/// The proxy hooks that resolve RTK from `env` and the managed install under `home`.
pub fn native_proxy_hooks(home: PathBuf, env: HashMap<OsString, OsString>) -> Arc<dyn ProxyHooks> {
    Arc::new(NativeProxyHooks { home, env })
}

struct NativeProxyHooks {
    #[expect(dead_code, reason = "red: the rewrite lands with the fix")]
    home: PathBuf,
    #[expect(dead_code, reason = "red: the rewrite lands with the fix")]
    env: HashMap<OsString, OsString>,
}

impl ProxyHooks for NativeProxyHooks {
    fn run<'a>(
        &'a self,
        _hooks: &'a [DeferredProxyHook],
        _data: &'a Map<String, Value>,
    ) -> BoxFut<'a, Result<ProxyResult, DriverError>> {
        Box::pin(async { Ok(ProxyResult::Unchanged) })
    }
}

/// Whether `command` runs a pytest collection, whose summary RTK erases (proxy_hooks.py:70-85).
#[cfg_attr(not(test), expect(dead_code, reason = "red: the fix calls it"))]
fn pytest_collection_command(_command: &str) -> bool {
    false
}

/// Whether the rewrite moved the launcher ahead of the leading assignments or `cd`
/// (proxy_hooks.py:94-101).
#[cfg_attr(not(test), expect(dead_code, reason = "red: the fix calls it"))]
fn detaches_shell_context(_command: &str, _transformed: &str) -> bool {
    false
}

/// Whether the rewrite dropped a segment's package-manager launcher (proxy_hooks.py:104-123).
#[cfg_attr(not(test), expect(dead_code, reason = "red: the fix calls it"))]
fn drops_package_manager_launcher(_command: &str, _transformed: &str) -> bool {
    false
}

/// Whether the rewrite can be a safe shell command and is no RTK diagnostic
/// (proxy_hooks.py:126-135).
#[cfg_attr(not(test), expect(dead_code, reason = "red: the fix calls it"))]
fn is_plausible_rewrite(_transformed: &str) -> bool {
    true
}

/// Whether Claude Code's linked-worktree containment would refuse an `rtk git` rewrite
/// (proxy_hooks.py:138-150).
#[cfg_attr(not(test), expect(dead_code, reason = "red: the fix calls it"))]
fn is_refused_worktree_git_rewrite(
    _source: SessionSource,
    _cwd: Option<&Path>,
    _transformed: &str,
) -> bool {
    false
}
