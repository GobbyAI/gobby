//! Python's `gobby.plans.symbol_index_scope`: the filesystem root and code-index projects a
//! symbol validation reads, and the index reads it needs. The reads are a trait, as Python's
//! `SymbolIndexStorage` is a Protocol; the code index owns the real implementation.
//!
//! Named differences from Python, both about unusual project roots:
//! - D2: the overlay id hashes the lossy UTF-8 form of the root, as the code index does, so it
//!   differs for a root that is not valid UTF-8.
//! - D3: a leading `~` in the root expands to the user's home, but `~user` stays literal.

use std::path::{Path, PathBuf};

use gobby_core::{deployment::resolve_user_path, project::code_index_id_for_canonical_root};

use super::strip;

/// Python's `SymbolValidationScope`: where target files are read, and which code-index projects
/// describe them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolValidationScope {
    pub filesystem_root: PathBuf,
    pub primary_project_id: String,
    pub parent_project_id: Option<String>,
}

impl SymbolValidationScope {
    /// The primary project, then the parent project of an isolated checkout.
    #[must_use]
    pub fn project_ids(&self) -> Vec<&str> {
        let mut ids = vec![self.primary_project_id.as_str()];
        ids.extend(self.parent_project_id.as_deref());
        ids
    }
}

/// One project-context field as the caller supplied it. Python reads a mapping, where a
/// missing key and `None` are both absent and any value that is not a string is `NonText`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ContextValue {
    #[default]
    Absent,
    Text(String),
    NonText,
}

/// The project context Python receives as a mapping.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectContext {
    pub id: ContextValue,
    pub project_path: ContextValue,
    pub parent_project_id: ContextValue,
    pub parent_project_path: ContextValue,
}

/// A failed code-index read, where Python catches `psycopg.Error`. Displays as its message,
/// which validation copies into issue messages. Untrusted: escape before display. An
/// implementation must keep database addresses, users and connection strings out of it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct IndexReadError(pub String);

/// The fields of a project's index statistics that symbol validation reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedProject {
    /// The checkout the index was built from; `None` when the record has none.
    pub root_path: Option<String>,
}

/// The fields of an indexed file record that symbol validation reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFile {
    pub content_hash: String,
    pub symbol_count: i64,
}

/// The fields of an indexed symbol that symbol validation reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSymbol {
    /// The symbol's index id. Consumer coverage ignores a symbol whose id is missing or empty.
    pub id: Option<String>,
    pub qualified_name: String,
}

/// The code-index reads symbol validation needs (Python's `SymbolIndexStorage`).
pub trait SymbolIndexStorage {
    /// This machine's index record for the project; `None` when it has no index.
    fn get_project_stats(&self, project_id: &str)
    -> Result<Option<IndexedProject>, IndexReadError>;

    /// The record of the file version this machine selects; `None` when it selects none. A file
    /// recorded as deleted has a marker record, whose hash matches no content.
    fn get_file(
        &self,
        project_id: &str,
        file_path: &str,
    ) -> Result<Option<IndexedFile>, IndexReadError>;

    /// The parent record an isolated checkout pins for the file, with the project id that
    /// owns it; `None` when nothing is pinned or a local state shadows the pin.
    fn get_pinned_file(
        &self,
        project_id: &str,
        file_path: &str,
    ) -> Result<Option<(String, IndexedFile)>, IndexReadError>;

    /// The symbols indexed for the file at one content hash.
    fn get_symbols_for_file(
        &self,
        project_id: &str,
        file_path: &str,
        content_hash: &str,
    ) -> Result<Vec<IndexedSymbol>, IndexReadError>;

    /// The files that use the symbol, as the project's index records them.
    fn get_symbol_usages(
        &self,
        project_id: &str,
        symbol_id: &str,
    ) -> Result<Vec<String>, IndexReadError>;
}

/// Python's `visible_indexed_file`: the project's own record, or else the parent record an
/// isolated checkout pins, with the project id whose symbols describe it.
///
/// # Errors
/// Returns the first failed read.
pub fn visible_indexed_file<S: SymbolIndexStorage + ?Sized>(
    storage: &S,
    scope: &SymbolValidationScope,
    file_path: &str,
) -> Result<(String, Option<IndexedFile>), IndexReadError> {
    let indexed_file = storage.get_file(&scope.primary_project_id, file_path)?;
    if indexed_file.is_none()
        && scope.parent_project_id.is_some()
        && let Some((project_id, pinned)) =
            storage.get_pinned_file(&scope.primary_project_id, file_path)?
    {
        return Ok((project_id, Some(pinned)));
    }
    Ok((scope.primary_project_id.clone(), indexed_file))
}

/// Python's `resolve_validation_scope`. An isolated checkout (both parent fields present)
/// reads its own overlay project, whose id derives from the canonical root, then the parent.
///
/// # Errors
/// Returns Python's message for a missing, incomplete or mismatched context.
pub fn resolve_validation_scope(
    context: Option<&ProjectContext>,
    expected_project_id: Option<&str>,
) -> Result<SymbolValidationScope, String> {
    let Some(context) = context else {
        return Err("project context is missing".to_owned());
    };
    let (Some(project_id), Some(project_path)) = (
        nonempty_context_string(&context.id),
        nonempty_context_string(&context.project_path),
    ) else {
        return Err("project context requires id and project_path".to_owned());
    };
    let has_parent_id = context.parent_project_id != ContextValue::Absent;
    let has_parent_path = context.parent_project_path != ContextValue::Absent;
    if has_parent_id != has_parent_path {
        return Err(
            "isolation context requires parent_project_id and parent_project_path together"
                .to_owned(),
        );
    }

    // Python's `_canonical_root`: `expanduser().resolve()`, which never fails non-strict.
    let filesystem_root = resolve_user_path(Path::new(project_path));
    let mut logical_project_id = project_id;
    let mut primary_project_id = project_id.to_owned();
    let mut parent_project_id = None;
    if has_parent_id {
        let (Some(parent_id), Some(_)) = (
            nonempty_context_string(&context.parent_project_id),
            nonempty_context_string(&context.parent_project_path),
        ) else {
            return Err("isolation parent fields must be non-empty strings".to_owned());
        };
        if project_id != parent_id {
            return Err("isolation context id does not match parent_project_id".to_owned());
        }
        logical_project_id = parent_id;
        primary_project_id = code_index_id_for_canonical_root(&filesystem_root);
        parent_project_id = Some(parent_id.to_owned());
    }

    if let Some(expected) = expected_project_id
        && expected != logical_project_id
    {
        return Err(format!(
            "project context does not match the requested logical project {expected}"
        ));
    }
    Ok(SymbolValidationScope {
        filesystem_root,
        primary_project_id,
        parent_project_id,
    })
}

/// Python's `_nonempty_context_string`: a string, stripped, and not empty.
fn nonempty_context_string(value: &ContextValue) -> Option<&str> {
    match value {
        ContextValue::Text(text) => Some(strip(text)).filter(|stripped| !stripped.is_empty()),
        ContextValue::Absent | ContextValue::NonText => None,
    }
}
