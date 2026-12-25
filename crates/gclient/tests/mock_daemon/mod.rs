#![allow(dead_code)]

#[cfg(unix)]
use gobby_client as client;
#[cfg(unix)]
pub mod host;
pub mod lease_admission;
pub mod project_jobs;
mod transport;

#[cfg(unix)]
#[allow(unused_imports)]
pub use host::{
    live_workspace_on_direct_host, live_workspace_on_direct_host_terminals, DirectHost,
};
pub use transport::*;
