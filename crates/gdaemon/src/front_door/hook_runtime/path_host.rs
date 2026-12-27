//! The hub's process facts for the path helpers (`PathHost`), derived from injected
//! `Path.home()`, `get_gobby_home()`, `claude_config_home()` and `tempfile.gettempdir()`,
//! which `HubPathFacts::from_process` reads from the hub process.
//! Dormant: only tests call it until the joint switch binds the pass.

use std::path::{Path, PathBuf};

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::paths::{PathHost, PlanConversation};
use gobby_workflows::condition::helpers::read_path_patterns::HostEnvironment;
use gobby_workflows::normalize::{EXTRA_TEMP_ROOTS, PROVIDER_USER_DIRECTORIES};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};

use crate::front_door::hook_execution::UnboundCheckoutBackend;

#[cfg(unix)]
mod process;

/// The hub inputs `PathHost` derives from.
pub struct HubPathFacts {
    /// `Path.home()`.
    pub home: PathBuf,
    /// `get_gobby_home()`.
    pub gobby_home: PathBuf,
    /// `claude_config_home()`.
    pub claude_config_home: PathBuf,
    /// `tempfile.gettempdir()`.
    pub temp_dir: PathBuf,
    /// The hub process's working directory, for `Path.absolute()`.
    pub cwd: PathBuf,
    /// The hub process's environment.
    pub environment: HostEnvironment,
}

#[cfg(not(unix))]
impl HubPathFacts {
    /// No non-POSIX `Path.home()` or `tempfile.gettempdir()` is ported, so there are no
    /// facts.
    pub fn from_process() -> Option<Self> {
        None
    }
}

/// The process-level `PathHost`. The two per-hook plan fields stay `None`.
pub fn path_host(facts: HubPathFacts) -> PathHost {
    let HubPathFacts {
        home,
        gobby_home,
        claude_config_home,
        temp_dir,
        cwd,
        environment,
    } = facts;
    let local = LocalCheckout::default();
    let mut node = UnboundCheckoutBackend;
    let delivery_cwd = cwd.to_string_lossy().into_owned();
    let mut reads = CheckoutReads::new(EpochScope::Local, &delivery_cwd, &local, &mut node);
    // `resolve_tool_path(path, None)` on the hub: expands `~`, refuses a relative path.
    let mut tool_path = |path: &Path| {
        path.to_str()
            .and_then(|text| reads.resolve_tool_path(text, None).ok().flatten())
    };
    // `Path.resolve()` and `os.path.realpath`: joined onto `cwd` first, so the path is
    // absolute and a leading `~` stays a literal name.
    let mut resolve = |path: &Path| tool_path(&cwd.join(path));

    let resolved_home = resolve(&home).unwrap_or_else(|| cwd.join(&home));
    let mut temp_roots = Vec::new();
    for root in std::iter::once(temp_dir.clone()).chain(EXTRA_TEMP_ROOTS.map(PathBuf::from)) {
        if let Some(root) = resolve(&root)
            && !temp_roots.contains(&root)
        {
            temp_roots.push(root);
        }
    }
    let mut transcript_roots = Vec::new();
    for root in [
        claude_config_home.join("projects"),
        home.join(".claude").join("projects"),
    ] {
        let real = resolve(&root);
        for form in std::iter::once(root).chain(real) {
            let form = form.to_string_lossy().into_owned();
            if !transcript_roots.contains(&form) {
                transcript_roots.push(form);
            }
        }
    }
    let gobby_dirs = [gobby_home.clone(), home.join(".gobby")];
    let mut credential_roots = Vec::new();
    let resolved: Vec<PathBuf> = gobby_dirs
        .iter()
        .filter_map(|root| tool_path(root))
        .collect();
    let absolute = gobby_dirs.iter().map(|root| cwd.join(root));
    for root in resolved.into_iter().chain(absolute) {
        if !credential_roots.contains(&root) {
            credential_roots.push(root);
        }
    }

    PathHost {
        resolved_home,
        temp_roots,
        transcript_roots,
        workspaces_root: Some(gobby_home.join("agents_workspaces")),
        environment,
        credential_roots,
        plan_project_path: None,
        plan_canonical_file_path: None,
        plan_provider_dirs: PROVIDER_USER_DIRECTORIES
            .iter()
            .map(|(name, directory)| ((*name).to_owned(), (*directory).to_owned()))
            .collect(),
        plan_temp_root: Some(temp_dir),
        // A terminal's hook does not say which conversation writes. The driver narrows this
        // for a web chat.
        plan_conversation: PlanConversation::Unchecked,
    }
}
