//! Binds the managed datastores to one of this host's Tailscale addresses.

use std::net::Ipv4Addr;

use gobby_core::child::{CancelSignal, ProviderEnvironment};
use serde_json::Value;

use crate::services::Services;
use crate::services::environment::Hub;

/// The hub settings that tell clients where the datastores are.
pub trait SharedEndpoints: Hub {
    /// Stores the endpoints that [`endpoints`] makes for `host`, all of them or none.
    fn publish(&self, host: &str) -> impl Future<Output = Result<(), String>> + Send;
}

#[derive(Debug, PartialEq, Eq)]
pub struct Exposed {
    pub bind: Ipv4Addr,
    pub host: String,
}

/// Accepts loopback, or an IPv4 address that `tailscale` names as this host's.
pub async fn validate_bind(
    _value: &str,
    _environment: &ProviderEnvironment,
    _cancel: &CancelSignal,
) -> Result<Ipv4Addr, String> {
    Err("not written yet".to_owned())
}

/// The DNS name that clients dial, in lower-case ASCII.
pub fn validate_host(_value: &str) -> Result<String, String> {
    Err("not written yet".to_owned())
}

/// The settings to store for `host`. `qdrant_port` is the stored `databases.qdrant.port`.
pub fn endpoints(
    _host: &str,
    _qdrant_port: Option<&Value>,
) -> Result<[(&'static str, String); 3], String> {
    Err("not written yet".to_owned())
}

/// Binds the services to `bind`, starts them, and then publishes `host`. After a failure the
/// earlier bootstrap file and the earlier state of the services come back.
pub async fn expose(
    _services: &Services,
    _hub: &impl SharedEndpoints,
    _bind: &str,
    _host: &str,
    _cancel: &CancelSignal,
) -> Result<Exposed, String> {
    Err("not written yet".to_owned())
}
