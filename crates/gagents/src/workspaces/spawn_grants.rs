//! Admitted inputs and output scopes for fresh agent workspace preparation.

use std::path::PathBuf;

use uuid::Uuid;

use super::definition_binding::DefinitionBindingRequest;

/// Scope and capabilities resolved by spawn admission, never from saved grants.
pub struct SpawnWorkspaceRequest<'a> {
    pub binding: &'a DefinitionBindingRequest,
    pub local_machine_id: Uuid,
    pub allow_external_checkout: bool,
    pub read_all_workspaces: bool,
    pub allow_managed_binaries: bool,
    pub extra_write_paths: &'a [PathBuf],
}

/// Session workspace scope and the effective sandbox write exceptions.
#[derive(Debug, PartialEq, Eq)]
pub struct SpawnWorkspaceGrants {
    pub reads: Vec<PathBuf>,
    pub writes: Vec<PathBuf>,
    pub extra_write_paths: Vec<PathBuf>,
}
