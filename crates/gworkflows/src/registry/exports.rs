//! Post-commit export effects for the MCP registry.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use gobby_core::json::Json;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::mcp::{ToolCaller, ToolContext};
use gobby_core::pyyaml::{KeyOrder, safe_dump};
use gobby_core::workflow_export::{ExportError, ExportKind, ExportName, ExportRoot, ExportScope};
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use super::RuleServices;

pub(super) enum Destination {
    Global(PathBuf),
    Project(PathBuf),
}

impl Destination {
    pub(super) fn global(services: &RuleServices) -> Option<Self> {
        services.export_home.get().cloned().map(Self::Global)
    }

    fn scope(&self) -> ExportScope<'_> {
        match self {
            Self::Global(home) => ExportScope::Global(home),
            Self::Project(checkout) => ExportScope::Project(checkout),
        }
    }

    fn workflows_root(&self) -> PathBuf {
        match self {
            Self::Global(home) => home.join("workflows"),
            Self::Project(checkout) => checkout.join(".gobby/workflows"),
        }
    }
}

/// The request supplies a selector, while the checkout inventory supplies the root.
/// The outer option distinguishes an unverified checkout from a dev tree that skips export.
pub(super) async fn project_destination(
    services: &RuleServices,
    ctx: &ToolContext,
    requested: &Path,
) -> Option<Option<Destination>> {
    let project = match ctx.caller.as_ref()? {
        ToolCaller::Session { project_id, .. } | ToolCaller::Agent { project_id, .. } => project_id,
        _ => return None,
    };
    let home = services.export_home.get()?.clone();
    let machine = tokio::task::spawn_blocking(move || read_machine_id_from_home(&home))
        .await
        .ok()?
        .ok()?;
    let row = services
        .pool()
        .get()
        .await
        .ok()?
        .query_opt(
            "SELECT root_path FROM project_checkouts \
         WHERE project_id = $1::text::uuid AND machine_id = $2::text::uuid",
            &[&project, &machine],
        )
        .await
        .ok()??;
    let path = PathBuf::from(row.try_get::<_, String>(0).ok()?);
    if !path.is_absolute() || path != requested {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        let dev_tree = path
            .ancestors()
            .any(|parent| parent.join("src/gobby/install/shared").is_dir());
        (!dev_tree).then_some(Destination::Project(path))
    })
    .await
    .ok()
}

pub(super) async fn bundled_name(services: &RuleServices, kind: ExportKind, name: &str) -> bool {
    let table = match kind {
        ExportKind::Rule => "rule_definitions",
        ExportKind::Variable => "session_variable_defaults",
        _ => return true,
    };
    let Ok(client) = services.pool().get().await else {
        return true;
    };
    let query = format!(
        "SELECT EXISTS (SELECT 1 FROM {table} WHERE name = $1 AND deleted_at IS NULL AND tags ? 'gobby')"
    );
    client
        .query_one(&query, &[&name])
        .await
        .ok()
        .and_then(|row| row.try_get::<_, bool>(0).ok())
        .unwrap_or(true)
}

pub(super) fn exportable_token(token: Option<&Value>) -> bool {
    let Some(token) = token.and_then(Value::as_str) else {
        return true;
    };
    token.is_empty()
        || token
            .strip_prefix("${")
            .and_then(|token| token.strip_suffix('}'))
            .is_some_and(|name| {
                !name.is_empty()
                    && !name.starts_with(|first: char| first.is_ascii_digit())
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            })
}

type Pending = HashMap<PathBuf, Weak<()>>;
type Gate = AsyncMutex<Pending>;
type MutationGates = HashMap<(&'static str, String), Weak<Gate>>;

#[derive(Default)]
pub(super) struct Coordinator(Mutex<MutationGates>);

impl Coordinator {
    pub(super) async fn begin(&self, kind: ExportKind, name: &str) -> Mutation {
        let name = name.to_owned();
        let gate = {
            let mut gates = self.0.lock().unwrap_or_else(|error| error.into_inner());
            gates.retain(|_, gate| gate.strong_count() != 0);
            let entry = gates.entry((kind.directory(), name.clone())).or_default();
            entry.upgrade().unwrap_or_else(|| {
                let gate = Arc::new(Gate::default());
                *entry = Arc::downgrade(&gate);
                gate
            })
        };
        let pending = Arc::clone(&gate).lock_owned().await;
        Mutation {
            kind,
            name,
            gate,
            pending,
        }
    }
}

pub(super) struct Mutation {
    kind: ExportKind,
    name: String,
    gate: Arc<Gate>,
    pending: OwnedMutexGuard<Pending>,
}

impl Mutation {
    /// Record the effect in commit order, then release the gate before scheduling blocking work.
    /// A superseded effect cannot touch the destination even if its worker starts much later.
    pub(super) async fn finish(self, destination: Destination, document: Option<Value>) {
        let Self {
            kind,
            name,
            gate,
            mut pending,
        } = self;
        let root = destination.workflows_root();
        let ticket = Arc::new(());
        pending.retain(|_, ticket| ticket.strong_count() != 0);
        pending.insert(root.clone(), Arc::downgrade(&ticket));
        drop(pending);

        let result = tokio::task::spawn_blocking(move || {
            let pending = gate.blocking_lock();
            let current = pending.get(&root).and_then(Weak::upgrade);
            if !current.is_some_and(|current| Arc::ptr_eq(&current, &ticket)) {
                return Ok(());
            }
            let name = ExportName::new(&name)?;
            let root = ExportRoot::hold(destination.scope(), kind)?;
            if let Some(document) = document {
                let yaml = safe_dump(&Json::from(&document), KeyOrder::Insertion);
                root.replace(&name, yaml.as_bytes())?;
            } else if let Some(observed) = root.observe(&name)? {
                root.unlink_checked(observed)?;
            }
            Ok::<_, ExportError>(())
        })
        .await;
        if !matches!(result, Ok(Ok(()))) {
            tracing::warn!(?kind, "workflow definition file effect failed after commit");
        }
    }
}
