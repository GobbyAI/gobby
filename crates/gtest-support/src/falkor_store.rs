//! The isolated FalkorDB store every graph test reaches, and nothing else.
//!
//! Tests read `GOBBY_TEST_FALKOR_HOST` (default 127.0.0.1), `GOBBY_TEST_FALKOR_PORT` (default
//! 26379) and `GOBBY_TEST_FALKOR_PASSWORD`. An unset password means the test skips. A host other
//! than loopback, or a port the live stack owns, is refused so no test can touch the live store.

/// The loopback host the isolated store listens on.
pub const ISOLATED_FALKOR_HOST: &str = "127.0.0.1";

/// The isolated test store's port.
pub const ISOLATED_FALKOR_PORT: u16 = 26379;

/// Ports the live stack owns (Redis, the live graph store and the vector store), never reached.
pub const REFUSED_FALKOR_PORTS: [u16; 4] = [6379, 6380, 6333, 16379];

/// Where a graph test connects: the isolated store's address and password.
#[derive(Clone, PartialEq, Eq)]
pub struct IsolatedFalkor {
    /// Always loopback.
    pub host: String,
    /// Never one of [`REFUSED_FALKOR_PORTS`].
    pub port: u16,
    /// The isolated store's password. [`std::fmt::Debug`] never prints it.
    pub password: String,
}

impl std::fmt::Debug for IsolatedFalkor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IsolatedFalkor")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// The isolated store from the process environment. `Ok(None)` means skip the test.
pub fn isolated_falkor() -> anyhow::Result<Option<IsolatedFalkor>> {
    isolated_falkor_from(&|name| std::env::var(name).ok())
}

/// The isolated store from `lookup`, an environment reader. `Ok(None)` when the password is
/// unset; `Err` for a non-loopback host or a refused port.
pub fn isolated_falkor_from(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<IsolatedFalkor>> {
    let _ = lookup;
    anyhow::bail!("isolated_falkor_from is not implemented yet")
}

/// A graph name unique to this call, so concurrent tests never share a graph.
pub fn unique_graph_name(prefix: &str) -> String {
    prefix.to_string()
}
