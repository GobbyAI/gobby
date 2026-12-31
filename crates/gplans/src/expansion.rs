//! Dormant plan expansion compilation and validation.

mod contract;
mod manifest;
mod model;
mod qa;
mod validation;

pub use contract::{ContractCompileInput, compile_contract_spec, compile_contract_structure};
pub use manifest::{
    ContractManifest, ManifestRefusal, derive_manifest_entries, prepare_contract_manifest,
};
pub use model::normalize_model_spec;
pub use qa::{check_shape, compile_qa_checkpoint};
pub use validation::{validate_applied_run, validate_compiled_spec};
