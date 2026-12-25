//! Reload of landed workflow files from registered checkouts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{fs, io::ErrorKind};

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_templates::landed_import::{
    retire_landed_agents, retire_landed_rules, retire_landed_variables, upsert_landed_agent,
    upsert_landed_rule_file, upsert_landed_variable,
};
use gobby_workflows::condition::{self, regex_specs::cap_patterns};
use gobby_workflows::definitions::RuleDefinitionBody;
use gobby_workflows::engine::compiled::condition_functions;
use serde_json::Value;
use uuid::Uuid;

#[cfg(unix)]
use crate::import::read_provider::git_pointer;
use crate::import::{ImportKind, ImportPlan, ScanState, scan_landed};
#[cfg(windows)]
use crate::import::{read_provider::Selection, scan_held};
use crate::store::{PipelineStore, landed_import};

const CHECKOUT_FREE: [Uuid; 4] = [
    Uuid::nil(),
    Uuid::from_u128(1),
    Uuid::from_u128(2),
    Uuid::from_u128(0x60887),
];

/// A checkout selected from the local machine's registered projects.
#[derive(Debug)]
pub struct RegisteredCheckout {
    project_id: Uuid,
    root: PathBuf,
}

impl RegisteredCheckout {
    pub fn project_id(&self) -> Uuid {
        self.project_id
    }
}

/// A scan of the global workflow files and any selected project checkouts.
pub struct ReloadPlan(Vec<PlannedScan>);

struct PlannedScan {
    scan: ImportPlan,
    #[cfg(windows)]
    selection: Option<Selection>,
}

impl PlannedScan {
    fn is_current(&self) -> bool {
        #[cfg(windows)]
        {
            self.selection.as_ref().is_none_or(Selection::is_current)
        }
        #[cfg(not(windows))]
        {
            true
        }
    }
}

#[derive(Debug, Default)]
pub struct ReloadReport {
    pub synced: usize,
    pub orphaned: u64,
    pub errors: Vec<crate::import::ImportIssue>,
}

/// Select local registered roots. A supplied project has already been admitted by the caller.
pub async fn registered_checkouts(
    pool: &Pool,
    machine_id: Uuid,
    project_id: Option<Uuid>,
) -> Result<Vec<RegisteredCheckout>, DomainError> {
    let client = pool.get().await.map_err(DomainError::internal)?;
    let rows = client
        .query(
            "SELECT c.project_id, c.root_path
             FROM project_checkouts c JOIN projects p ON p.id = c.project_id
             WHERE c.machine_id = $1 AND p.deleted_at IS NULL
               AND ($2::uuid IS NULL OR c.project_id = $2)
               AND NOT (c.project_id = ANY($3::uuid[]))
             ORDER BY c.project_id",
            &[&machine_id, &project_id, &CHECKOUT_FREE.as_slice()],
        )
        .await
        .map_err(DomainError::internal)?;
    rows.iter()
        .map(|row| {
            Ok(RegisteredCheckout {
                project_id: row.try_get(0)?,
                root: PathBuf::from(row.try_get::<_, &str>(1)?),
            })
        })
        .collect::<Result<_, tokio_postgres::Error>>()
        .map_err(DomainError::internal)
}

/// Read the workflow files under the daemon home and the selected checkout roots.
///
/// This reads the filesystem synchronously. An async adapter should run it off the runtime.
pub fn plan_reload(home: &Path, checkouts: &[RegisteredCheckout]) -> ReloadPlan {
    let global = PlannedScan {
        scan: scan_landed(home, None),
        #[cfg(windows)]
        selection: None,
    };
    #[cfg(unix)]
    let projects = checkouts.iter().filter_map(|checkout| {
        let main = main_checkout(&checkout.root)?;
        Some(PlannedScan {
            scan: scan_landed(&main, Some(checkout.project_id)),
        })
    });
    #[cfg(windows)]
    let projects = checkouts.iter().filter_map(|checkout| {
        let selection = Selection::admit(&checkout.root)?;
        let scan = scan_held(selection.root(), Some(checkout.project_id));
        selection.is_current().then_some(PlannedScan {
            scan,
            selection: Some(selection),
        })
    });
    #[cfg(any(unix, windows))]
    let plans = std::iter::once(global).chain(projects).collect();
    #[cfg(not(any(unix, windows)))]
    let plans = {
        let _ = checkouts;
        vec![global]
    };
    ReloadPlan(plans)
}

#[cfg(unix)]
fn main_checkout(registered: &Path) -> Option<PathBuf> {
    if !registered.is_absolute() {
        return None;
    }
    let root = registered.canonicalize().ok()?;
    if !root.is_dir() {
        return None;
    }
    for ancestor in root.ancestors() {
        let marker = ancestor.join(".git");
        match fs::symlink_metadata(&marker) {
            Ok(entry) if entry.is_dir() || (entry.is_symlink() && marker.is_dir()) => break,
            Ok(entry) if entry.is_file() => {
                let pointer = git_pointer(ancestor, ".git")?;
                let git_dir = ancestor
                    .join(pointer.trim().strip_prefix("gitdir:")?.trim())
                    .canonicalize()
                    .ok()?;
                let worktrees = git_dir.parent()?;
                let git = worktrees.parent()?;
                if worktrees
                    .file_name()
                    .is_some_and(|name| name == "worktrees")
                    && git.file_name().is_some_and(|name| name == ".git")
                {
                    let backlink = git_pointer(&git_dir, "gitdir")?;
                    if git_dir.join(backlink.trim()).canonicalize().ok()? != marker {
                        return None;
                    }
                    return git.parent().map(Path::to_path_buf);
                }
                break;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    Some(root)
}

/// Publish a scan, allowing project retirement only after a complete and successful import.
pub async fn apply_reload(
    store: &PipelineStore,
    plan: &ReloadPlan,
) -> Result<ReloadReport, DomainError> {
    let mut report = ReloadReport::default();
    for planned in &plan.0 {
        if planned.is_current() {
            apply_scan(store, planned, &mut report).await?;
        }
    }
    Ok(report)
}

async fn apply_scan(
    store: &PipelineStore,
    planned: &PlannedScan,
    report: &mut ReloadReport,
) -> Result<(), DomainError> {
    let scan = &planned.scan;
    let scope = scan.project_id().map(|project| project.to_string());
    let pool = store.landed_import_pool();
    let mut complete = scan.state() == ScanState::Complete;
    let mut inventory = BTreeMap::<ImportKind, BTreeSet<String>>::new();
    report.errors.extend_from_slice(scan.issues());
    for file in scan.files() {
        if !planned.is_current() {
            return Ok(());
        }
        let write = match file.kind {
            ImportKind::Agent => {
                upsert_landed_agent(pool, scope.as_deref(), file.body.clone(), cap_patterns).await
            }
            ImportKind::Rule => {
                upsert_landed_rule_file(
                    pool,
                    scope.as_deref(),
                    file.body.clone(),
                    cap_patterns,
                    admit_rule,
                )
                .await
            }
            ImportKind::Variable => {
                upsert_landed_variable(pool, scope.as_deref(), file.body.clone(), cap_patterns)
                    .await
            }
            ImportKind::Pipeline => landed_import::upsert(store, scan.project_id(), file).await,
        };
        match write {
            Ok(()) => {
                report.synced += 1;
                inventory
                    .entry(file.kind)
                    .or_default()
                    .extend(file.names.iter().cloned());
            }
            Err(error) => {
                complete = false;
                report.errors.push(crate::import::ImportIssue {
                    path: file.path.clone(),
                    message: match error.class() {
                        DomainErrorClass::Validation => "Invalid landed workflow definition",
                        DomainErrorClass::Conflict | DomainErrorClass::Forbidden => {
                            "Landed workflow definition conflicts with existing ownership"
                        }
                        _ => "Could not write landed workflow definition",
                    }
                    .into(),
                });
            }
        }
    }

    if let (true, Some(project), Some(scope)) = (complete, scan.project_id(), scope.as_deref()) {
        let empty = BTreeSet::new();
        let names = |kind| inventory.get(&kind).unwrap_or(&empty);
        let pipelines: Vec<_> = names(ImportKind::Pipeline).iter().cloned().collect();
        for kind in [
            ImportKind::Agent,
            ImportKind::Rule,
            ImportKind::Variable,
            ImportKind::Pipeline,
        ] {
            if !planned.is_current() {
                return Ok(());
            }
            report.orphaned += match kind {
                ImportKind::Agent => retire_landed_agents(pool, scope, names(kind)).await?,
                ImportKind::Rule => retire_landed_rules(pool, scope, names(kind)).await?,
                ImportKind::Variable => retire_landed_variables(pool, scope, names(kind)).await?,
                ImportKind::Pipeline => {
                    landed_import::retire(store, project, &pipelines).await? as u64
                }
            };
        }
    }
    Ok(())
}

/// Python's `validate_rule` refuses a rule whose conditions call a function outside its event's
/// vocabulary; the engine's admission check refuses the same rule here.
fn admit_rule(body: &Value) -> bool {
    let Ok(rule) = RuleDefinitionBody::parse(body) else {
        return false;
    };
    let functions = condition_functions(rule.event);
    std::iter::once(rule.when.as_deref())
        .chain(
            rule.effects
                .iter()
                .flat_map(|effect| [effect.when.as_deref(), effect.recovery_when.as_deref()]),
        )
        .flatten()
        .all(|source| condition::validate(source, &functions).is_ok())
}
