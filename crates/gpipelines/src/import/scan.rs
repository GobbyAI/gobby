use std::fs;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use gobby_core::checkout_paths::{Child, PathError, Target, children};
use gobby_templates::decode_definition_yaml;
use serde_json::Value;
use uuid::Uuid;

use super::{ImportFile, ImportIssue, ImportKind, ImportPlan, ScanState};

const DIRECTORIES: [&str; 4] = ["rules", "agents", "pipelines", "variables"];

pub(super) fn scan(root: &Path, project_id: Option<Uuid>) -> ImportPlan {
    let mut plan = ImportPlan {
        project_id,
        state: ScanState::Unavailable,
        files: Vec::new(),
        issues: Vec::new(),
    };
    let checkout_config = if project_id.is_some() { ".gobby" } else { "" };
    match directory(root, checkout_config) {
        Ok(Some(_)) => plan.state = ScanState::Complete,
        Ok(None) => return plan,
        Err(error) => {
            issue(
                &mut plan,
                PathBuf::from(checkout_config),
                path_message(&error),
            );
            return plan;
        }
    }
    let workflows = if project_id.is_some() {
        ".gobby/workflows"
    } else {
        "workflows"
    };
    let workflows_present = match directory(root, workflows) {
        Ok(selected) => selected.is_some(),
        Err(error) => {
            issue(&mut plan, PathBuf::from(workflows), path_message(&error));
            return plan;
        }
    };
    if workflows_present {
        for kind in DIRECTORIES {
            let path = Path::new(workflows).join(kind);
            if let Err(message) = scan_directory(root, &path, &mut plan) {
                issue(&mut plan, path, message);
            }
        }
    }
    if plan.state == ScanState::Complete && !matches!(directory(root, checkout_config), Ok(Some(_)))
    {
        issue(
            &mut plan,
            PathBuf::from(checkout_config),
            "Workflow root became unavailable",
        );
    }
    if plan.state == ScanState::Complete
        && !directory(root, workflows).is_ok_and(|selected| selected.is_some() == workflows_present)
    {
        issue(
            &mut plan,
            PathBuf::from(workflows),
            "Workflow directory changed during scan",
        );
    }
    plan
}

fn directory(root: &Path, path: &str) -> Result<Option<OwnedFd>, PathError> {
    match Target::resolve(root, path).and_then(Target::directory) {
        Ok(directory) => Ok(Some(directory)),
        // Target maps several filesystem errors to Missing. Only a confirmed absent
        // entry permits retirement on an empty scan.
        Err(PathError::Missing)
            if fs::symlink_metadata(root.join(path))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn scan_directory(root: &Path, path: &Path, plan: &mut ImportPlan) -> Result<(), &'static str> {
    let requested = path.to_str().ok_or("Invalid workflow path")?;
    let directory = match directory(root, requested) {
        Ok(Some(directory)) => directory,
        Ok(None) => return Ok(()),
        // Python skips a kind path that is not a directory. Only an ambiguous Missing is
        // classified, and only a confined regular file found through the held descriptors is
        // skipped; Outside, Denied and every other refusal keep the scan incomplete.
        Err(PathError::Missing)
            if Target::resolve(root, requested)
                .and_then(Target::file)
                .is_ok() =>
        {
            return Ok(());
        }
        Err(error) => return Err(path_message(&error)),
    };
    let mut entries = children(&directory).map_err(|_| "Could not list workflow directory")?;
    entries.sort_unstable_by(|left, right| left.name.cmp(&right.name));
    for entry in entries {
        let relative = path.join(&entry.name);
        if !matches!(
            relative.extension().and_then(|ext| ext.to_str()),
            Some("yml" | "yaml")
        ) {
            continue;
        }
        match read_file(root, &relative, &entry) {
            Ok(Some(file)) => plan.files.push(file),
            Ok(None) => {}
            Err(message) => issue(plan, relative, message),
        }
    }
    Ok(())
}

fn read_file(root: &Path, path: &Path, entry: &Child) -> Result<Option<ImportFile>, &'static str> {
    let requested = path.to_str().ok_or("Invalid workflow path")?;
    let target = Target::resolve(root, requested).map_err(|error| path_message(&error))?;
    if entry.is_dir() {
        return Ok(None);
    }
    let mut file = match target.open_file() {
        Ok(file) => file,
        // Python skips a dangling YAML link. Native skips one only when the listed name is itself
        // a link and a confined resolution of it proves its leaf absent below a held parent.
        // Every other refusal keeps the scan incomplete and retirement blocked.
        Err(PathError::Missing)
            if entry.is_link() && Target::resolve(root, requested).is_ok_and(Target::is_absent) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(path_message(&error)),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|_| "Could not read workflow YAML")?;
    let body = decode_definition_yaml(&text).map_err(|_| "Invalid workflow YAML")?;
    let (kind, names) = inventory(&body)?;
    Ok(Some(ImportFile {
        path: path.to_path_buf(),
        kind,
        names,
        body,
    }))
}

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

fn issue(plan: &mut ImportPlan, path: PathBuf, message: &'static str) {
    plan.state = ScanState::Incomplete;
    plan.issues.push(ImportIssue {
        path,
        message: message.to_owned(),
    });
}

fn path_message(error: &PathError) -> &'static str {
    match error {
        PathError::Outside => "Workflow path escapes the trusted root or changed during resolution",
        PathError::Missing => "Workflow path unavailable",
        PathError::Denied | PathError::Unopened(_) => "Could not open workflow path",
    }
}
