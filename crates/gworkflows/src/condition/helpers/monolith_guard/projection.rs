//! Project structured writes onto the current checkout without modifying it.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value as Json};

use super::super::{bind_with, text};
use super::{
    LINE_LIMIT, Projection, absolute_path, listed_path, local_projection, node_projection,
    project_root, py_splitlines, py_strip,
};
use crate::condition::value::{Dict, Value, truthy};
use crate::condition::{Args, HelperError};
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

pub(crate) fn projected_monolith_paths<B: NodeCheckoutBackend>(
    checkout: &mut CheckoutReads<'_, B>,
    root: Option<&str>,
    context_tool: Option<&Map<String, Json>>,
    context_event: Option<&Map<String, Json>>,
    args: &Args,
) -> Result<Value, HelperError> {
    let [tool_input, event_data] = bind_with(args, &["tool_input", "event_data"], 0)?;
    let Some(root) = project_root(root, checkout.node_origin()) else {
        return Ok(Value::List(Vec::new()));
    };
    let payload = match tool_input {
        Value::None => context_fields(context_tool)?,
        Value::Dict(payload) => payload,
        _ => Dict::new(),
    };
    let event = match event_data {
        event_data if !truthy(&event_data) => context_fields(context_event)?,
        Value::Dict(event_data) => event_data,
        _ => Dict::new(),
    };
    let mut projections = Projections {
        checkout,
        root,
        positions: HashMap::new(),
        files: Vec::new(),
    };

    match field(&payload, "patch").and_then(text) {
        Some(patch) => projections.apply_patch(patch),
        None => match field(&payload, "changes") {
            Some(Value::List(changes)) => {
                for change in changes {
                    if let Value::Dict(change) = change {
                        projections.apply_change(change);
                    }
                }
            }
            _ => projections.apply_change(&payload),
        },
    }
    for raw in list_field(&event, "canonical_file_paths")
        .iter()
        .chain(list_field(&payload, "file_paths"))
        .filter_map(text)
        .chain(input_path(&payload))
    {
        projections.get(raw);
    }
    Ok(Value::List(
        projections
            .files
            .into_iter()
            .filter(|file| {
                file.source.unavailable.is_some()
                    || file.source.current_count >= LINE_LIMIT
                    || file.projected_count >= LINE_LIMIT
            })
            .map(|file| Value::Str(listed_path(file.source).into()))
            .collect(),
    ))
}

fn context_fields(context: Option<&Map<String, Json>>) -> Result<Dict, HelperError> {
    let mut fields = Dict::new();
    for (key, value) in context.into_iter().flatten() {
        fields
            .insert(
                Value::Str(key.as_str().into()),
                Value::from_json(value).map_err(|_| HelperError::Exception)?,
            )
            .map_err(|_| HelperError::Exception)?;
    }
    Ok(fields)
}

fn field<'a>(dictionary: &'a Dict, key: &str) -> Option<&'a Value> {
    dictionary.get(&Value::Str(key.into())).ok().flatten()
}

fn list_field<'a>(dictionary: &'a Dict, key: &str) -> &'a [Value] {
    match field(dictionary, key) {
        Some(Value::List(values)) => values,
        _ => &[],
    }
}

fn input_path(dictionary: &Dict) -> Option<&str> {
    field(dictionary, "file_path")
        .filter(|value| truthy(value))
        .or_else(|| field(dictionary, "path"))
        .and_then(text)
}

struct Projections<'a, 'checkout, B: NodeCheckoutBackend> {
    checkout: &'a mut CheckoutReads<'checkout, B>,
    root: PathBuf,
    positions: HashMap<String, usize>,
    files: Vec<ProjectedFile>,
}

impl<B: NodeCheckoutBackend> Projections<'_, '_, B> {
    fn get(&mut self, raw_path: &str) -> Option<&mut ProjectedFile> {
        let absolute = absolute_path(&self.root, raw_path)?;
        let node_origin = self.checkout.node_origin();
        let mut source = if node_origin {
            node_projection(self.checkout, &self.root, &absolute)?
        } else {
            let path = resolve_candidate(Path::new(&absolute))?;
            local_projection(&self.root, &path)?
        };
        let position = *self
            .positions
            .entry(source.relative.clone())
            .or_insert_with(|| {
                let text = source.bytes.take().map(|bytes| {
                    let text = String::from_utf8_lossy(&bytes);
                    // The local Python text reader translates universal newlines.
                    if !node_origin && text.contains('\r') {
                        text.replace("\r\n", "\n").replace('\r', "\n")
                    } else {
                        text.into_owned()
                    }
                });
                let position = self.files.len();
                self.files.push(ProjectedFile {
                    projected_count: source.current_count,
                    source,
                    text,
                });
                position
            });
        self.files.get_mut(position)
    }

    fn apply_change(&mut self, change: &Dict) {
        let Some(file) = input_path(change).and_then(|path| self.get(path)) else {
            return;
        };
        if let Some(content) = field(change, "content").and_then(text) {
            file.projected_count = py_splitlines(content).len();
            file.text = Some(content.to_owned());
            return;
        }
        if let Some(Value::List(edits)) = field(change, "edits") {
            for edit in edits {
                if let Value::Dict(edit) = edit {
                    file.apply_edit(edit);
                }
            }
        } else {
            file.apply_edit(change);
        }
    }

    fn apply_patch(&mut self, patch: &str) {
        for operation in patch_operations(patch) {
            let Some(source) = self.get(operation.path) else {
                continue;
            };
            source.projected_count = match operation.kind {
                PatchKind::Add => operation.added,
                PatchKind::Delete => 0,
                PatchKind::Update => {
                    apply_delta(source.projected_count, operation.added, operation.removed)
                }
            };
            source.text = None;
            let count = source.projected_count;
            if let Some(destination) = operation.destination.and_then(|path| self.get(path)) {
                destination.projected_count = count;
                destination.text = None;
            }
        }
    }
}

fn resolve_candidate(path: &Path) -> Option<PathBuf> {
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        match ancestor.canonicalize() {
            Ok(mut resolved) => {
                if !missing.is_empty() && !resolved.is_dir() {
                    return None;
                }
                resolved.extend(missing.into_iter().rev());
                return Some(resolved);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // An existing link with an unresolvable target cannot be a missing component.
                match ancestor.symlink_metadata() {
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    _ => return None,
                }
                let Component::Normal(name) = ancestor.components().next_back()? else {
                    return None;
                };
                missing.push(name);
                ancestor = ancestor.parent()?;
            }
            _ => return None,
        }
    }
}

struct ProjectedFile {
    source: Projection,
    projected_count: usize,
    text: Option<String>,
}

impl ProjectedFile {
    fn apply_edit(&mut self, edit: &Dict) {
        let pair = [
            ("old_string", "new_string"),
            ("old_text", "new_text"),
            ("old", "new"),
        ]
        .into_iter()
        .find_map(|(old, new)| Some((text(field(edit, old)?)?, text(field(edit, new)?)?)));
        let Some((old, new)) = pair else {
            return;
        };
        let replace_all = field(edit, "replace_all").is_some_and(truthy);
        if let Some(current) = self.text.as_deref().filter(|current| current.contains(old)) {
            let updated = if replace_all {
                current.replace(old, new)
            } else {
                current.replacen(old, new, 1)
            };
            self.projected_count = py_splitlines(&updated).len();
            self.text = Some(updated);
            return;
        }
        // A known nonempty file has no matches in this branch. Without text, estimate one edit.
        if !(replace_all
            && self
                .text
                .as_ref()
                .is_some_and(|current| !current.is_empty()))
        {
            self.projected_count = apply_delta(
                self.projected_count,
                py_splitlines(new).len(),
                py_splitlines(old).len(),
            );
        }
        self.text = None;
    }
}

fn apply_delta(count: usize, added: usize, removed: usize) -> usize {
    if added >= removed {
        count.saturating_add(added - removed)
    } else {
        count.saturating_sub(removed - added)
    }
}

enum PatchKind {
    Add,
    Update,
    Delete,
}

struct PatchOperation<'a> {
    kind: PatchKind,
    path: &'a str,
    destination: Option<&'a str>,
    added: usize,
    removed: usize,
}

fn patch_operations(patch: &str) -> Vec<PatchOperation<'_>> {
    let mut operations: Vec<PatchOperation<'_>> = Vec::new();
    for line in py_splitlines(patch) {
        let header = [
            ("*** Add File: ", PatchKind::Add),
            ("*** Update File: ", PatchKind::Update),
            ("*** Delete File: ", PatchKind::Delete),
        ]
        .into_iter()
        .find_map(|(prefix, kind)| line.strip_prefix(prefix).map(|path| (kind, py_strip(path))));
        if let Some((kind, path)) = header {
            operations.push(PatchOperation {
                kind,
                path,
                destination: None,
                added: 0,
                removed: 0,
            });
        } else if let Some(operation) = operations.last_mut() {
            if let Some(destination) = line.strip_prefix("*** Move to: ") {
                operation.destination = Some(py_strip(destination)).filter(|path| !path.is_empty());
            } else if line.starts_with('+') && !line.starts_with("+++") {
                operation.added += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                operation.removed += 1;
            }
        }
    }
    operations
}
