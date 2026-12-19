//! Python's `gobby.plans.symbol_index_scope`: the filesystem root and code-index projects a
//! symbol validation reads, and the index reads it needs. The reads are a trait, as Python's
//! `SymbolIndexStorage` is a Protocol; the code index owns the real implementation.

use std::path::PathBuf;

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

/// The fields of an indexed file record that symbol validation reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFile {
    pub content_hash: String,
    pub symbol_count: i64,
}

/// The fields of an indexed symbol that symbol validation reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedSymbol {
    pub qualified_name: String,
}

/// The code-index reads symbol validation needs (Python's `SymbolIndexStorage`).
pub trait SymbolIndexStorage {
    /// The project's own record for the file; `None` when it has none or a local state
    /// records the file as deleted.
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
    let _ = (storage, scope, file_path);
    Err(IndexReadError(String::new()))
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
    let _ = (context, expected_project_id);
    Err(String::new())
}
