use std::path::Path;

#[cfg(any(unix, windows))]
use std::path::PathBuf;

#[cfg(any(unix, windows))]
use gobby_templates::decode_definition_yaml;
#[cfg(any(unix, windows))]
use serde_json::Value;
use uuid::Uuid;

#[cfg(any(unix, windows))]
use super::{
    ImportFile, ImportKind,
    read_provider::{Directory, Root},
};
use super::{ImportIssue, ImportPlan, ScanState};

#[cfg(any(unix, windows))]
const DIRECTORIES: [&str; 4] = ["rules", "agents", "pipelines", "variables"];

pub(super) fn scan(root: &Path, project_id: Option<Uuid>) -> ImportPlan {
    #[cfg(unix)]
    {
        scan_held(&Root::open(root), project_id)
    }
    #[cfg(windows)]
    {
        match Root::open(root) {
            Ok(root) => scan_held(&root, project_id),
            Err(message) => unavailable(
                project_id,
                Some(ImportIssue {
                    path: root.to_path_buf(),
                    message: message.into(),
                }),
            ),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = root;
        unavailable(project_id, None)
    }
}

fn unavailable(project_id: Option<Uuid>, issue: Option<ImportIssue>) -> ImportPlan {
    ImportPlan {
        project_id,
        state: ScanState::Unavailable,
        files: Vec::new(),
        issues: issue.into_iter().collect(),
    }
}

#[cfg(any(unix, windows))]
pub(crate) fn scan_held(root: &Root, project_id: Option<Uuid>) -> ImportPlan {
    let mut plan = unavailable(project_id, None);
    let config = Path::new(if project_id.is_some() { ".gobby" } else { "" });
    let admitted_config = match root.directory(config, false) {
        Ok(Some(directory)) => directory,
        Ok(None) => return plan,
        Err(error) => {
            issue(&mut plan, config.into(), error);
            return plan;
        }
    };
    plan.state = ScanState::Complete;
    let workflows = config.join("workflows");
    let admitted_workflows = match root.directory(&workflows, false) {
        Ok(selected) => selected,
        Err(error) => {
            issue(&mut plan, workflows, error);
            return plan;
        }
    };
    #[cfg(windows)]
    let mut kinds = Vec::new();
    if admitted_workflows.is_some() {
        for kind in DIRECTORIES {
            let path = workflows.join(kind);
            match root.directory(&path, true) {
                Ok(Some(directory)) => {
                    if let Err(message) = scan_directory(root, &directory, &path, &mut plan) {
                        issue(&mut plan, path.clone(), message);
                    }
                    #[cfg(windows)]
                    kinds.push((path, Some(directory)));
                }
                Ok(None) => {
                    #[cfg(windows)]
                    kinds.push((path, None));
                }
                Err(message) => issue(&mut plan, path, message),
            }
        }
    }
    #[cfg(windows)]
    if plan.state == ScanState::Complete {
        for (path, before) in kinds {
            if !directory_unchanged(root, &path, true, before.as_ref()) {
                issue(
                    &mut plan,
                    path,
                    "Workflow kind directory changed during scan",
                );
            }
        }
    }
    if plan.state == ScanState::Complete
        && !root.directory(config, false).is_ok_and(|after| {
            after.is_some_and(|after| Root::same_directory(&admitted_config, &after))
        })
    {
        issue(&mut plan, config.into(), "Workflow root became unavailable");
    }
    if plan.state == ScanState::Complete
        && !directory_unchanged(root, &workflows, false, admitted_workflows.as_ref())
    {
        issue(
            &mut plan,
            workflows,
            "Workflow directory changed during scan",
        );
    }
    plan
}

#[cfg(any(unix, windows))]
fn directory_unchanged(
    root: &Root,
    path: &Path,
    skip_file: bool,
    before: Option<&Directory>,
) -> bool {
    root.directory(path, skip_file)
        .is_ok_and(|after| match (before, after) {
            (None, None) => true,
            (Some(before), Some(after)) => Root::same_directory(before, &after),
            _ => false,
        })
}

#[cfg(any(unix, windows))]
fn scan_directory(
    root: &Root,
    directory: &Directory,
    path: &Path,
    plan: &mut ImportPlan,
) -> Result<(), &'static str> {
    for entry in root.entries(directory)? {
        let relative = path.join(Root::name(&entry));
        if !matches!(
            relative.extension().and_then(|ext| ext.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        match read_file(root.read_yaml(directory, &relative, &entry), &relative) {
            Ok(Some(file)) => plan.files.push(file),
            Ok(None) => {}
            Err(message) => issue(plan, relative, message),
        }
    }
    Ok(())
}

#[cfg(any(unix, windows))]
fn read_file(
    text: Result<Option<String>, &'static str>,
    path: &Path,
) -> Result<Option<ImportFile>, &'static str> {
    let Some(text) = text? else {
        return Ok(None);
    };
    let body = decode_definition_yaml(&text).map_err(|_| "Invalid workflow YAML")?;
    let (kind, names) = inventory(&body)?;
    Ok(Some(ImportFile {
        path: path.to_path_buf(),
        kind,
        names,
        body,
    }))
}

#[cfg(any(unix, windows))]
fn inventory(body: &Value) -> Result<(ImportKind, Vec<String>), &'static str> {
    if body.get("name").is_none()
        && let Some(rules) = body.get("rules").and_then(Value::as_object)
    {
        if rules
            .iter()
            .any(|(name, rule)| name.is_empty() || !rule.is_object())
        {
            return Err("Invalid grouped workflow rules");
        }
        return Ok((ImportKind::Rule, rules.keys().cloned().collect()));
    }
    let kind = match body.get("type").and_then(Value::as_str) {
        Some("agent") => ImportKind::Agent,
        Some("rule") => ImportKind::Rule,
        Some("variable") => ImportKind::Variable,
        Some("pipeline") => ImportKind::Pipeline,
        _ => return Err("Unsupported workflow kind"),
    };
    let name = if kind == ImportKind::Variable {
        body.get("variable")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
    } else {
        None
    };
    let name = name
        .or_else(|| body.get("name").and_then(Value::as_str))
        .filter(|name| !name.trim().is_empty())
        .ok_or("Missing workflow name")?;
    Ok((kind, vec![name.to_owned()]))
}

#[cfg(any(unix, windows))]
fn issue(plan: &mut ImportPlan, path: PathBuf, message: &'static str) {
    plan.state = ScanState::Incomplete;
    plan.issues.push(ImportIssue {
        path,
        message: message.to_owned(),
    });
}
