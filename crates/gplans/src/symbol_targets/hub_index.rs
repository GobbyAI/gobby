//! The symbol index reads over the hub (Python's `CodeIndexStorage`). Not ported yet: every
//! read fails.

use postgres::Client;
use uuid::Uuid;

use super::{IndexReadError, IndexedFile, IndexedProject, IndexedSymbol, SymbolIndexStorage};

/// One machine's view of the code index, over a connection the caller opened.
pub struct HubSymbolIndex;

impl HubSymbolIndex {
    pub fn new(_client: Client, _machine_id: Uuid) -> Self {
        Self
    }
}

fn unported<T>() -> Result<T, IndexReadError> {
    Err(IndexReadError("not ported".to_owned()))
}

impl SymbolIndexStorage for HubSymbolIndex {
    fn get_project_stats(
        &self,
        _project_id: &str,
    ) -> Result<Option<IndexedProject>, IndexReadError> {
        unported()
    }

    fn get_file(
        &self,
        _project_id: &str,
        _file_path: &str,
    ) -> Result<Option<IndexedFile>, IndexReadError> {
        unported()
    }

    fn get_pinned_file(
        &self,
        _project_id: &str,
        _file_path: &str,
    ) -> Result<Option<(String, IndexedFile)>, IndexReadError> {
        unported()
    }

    fn get_symbols_for_file(
        &self,
        _project_id: &str,
        _file_path: &str,
        _content_hash: &str,
    ) -> Result<Vec<IndexedSymbol>, IndexReadError> {
        unported()
    }

    fn get_symbol_usages(
        &self,
        _project_id: &str,
        _symbol_id: &str,
    ) -> Result<Vec<String>, IndexReadError> {
        unported()
    }
}
