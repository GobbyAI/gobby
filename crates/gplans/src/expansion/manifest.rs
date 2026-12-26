use std::path::Path;

/// The in-memory result of inspecting a plan for contract compilation.
#[derive(Debug, PartialEq, Eq)]
pub enum ContractManifest {
    Legacy,
    Existing,
    Synthesized(Vec<u8>),
}

/// Prepares the candidate manifest without changing the source file.
pub fn prepare_contract_manifest(
    _plan_path: &Path,
    _plan_bytes: &[u8],
    _plan_id_override: Option<&str>,
) -> Result<ContractManifest, String> {
    Ok(ContractManifest::Legacy)
}
