//! Auth family integration tests against the isolated test hub.

#[path = "auth_family/admission.rs"]
mod admission;
#[path = "auth_family/bootstrap.rs"]
mod bootstrap;
#[path = "auth_family/family.rs"]
mod family;
#[path = "auth_family/keys.rs"]
mod keys;
#[path = "auth_family/liveness.rs"]
mod liveness;
#[path = "auth_family/login.rs"]
mod login;
#[path = "auth_family/sessions.rs"]
mod sessions;
#[path = "auth_family/sign_in_consume.rs"]
mod sign_in_consume;
#[path = "auth_family/sign_in_mint.rs"]
mod sign_in_mint;
#[path = "auth_family/status.rs"]
mod status;
