//! The provider edge a sealed CLI child is routed through, as the Python sandbox routes it.
//!
//! A CLI verb that calls a language model or an embedding provider reaches it only through an
//! edge: the child's proxy variables name the edge, its trust-root variables name the edge's test
//! authority, and its loopback hosts (the daemon it is bound to and the test hub) stay direct.

use std::net::SocketAddr;
use std::path::PathBuf;

/// An HTTPS CONNECT edge a sealed CLI child's provider calls go through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) struct CliEdge {
    /// The edge's loopback CONNECT proxy.
    pub(in super::super) proxy: SocketAddr,
    /// The PEM file of the test authority whose leaves the edge serves.
    pub(in super::super) ca_file: PathBuf,
}

/// The variables that route a sealed CLI child through `edge`: none yet.
pub(in super::super) fn edge_env(edge: &CliEdge) -> Vec<(&'static str, String)> {
    let CliEdge { proxy, ca_file } = edge;
    let _ = (proxy, ca_file);
    Vec::new()
}
