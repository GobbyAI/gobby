//! The isolated FalkorDB store every graph test reaches, and nothing else.
//!
//! Tests read `GOBBY_TEST_FALKOR_HOST` (default 127.0.0.1), `GOBBY_TEST_FALKOR_PORT` (default
//! 26379) and `GOBBY_TEST_FALKOR_PASSWORD`. An unset password fails the test. A host other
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

/// The isolated store from the process environment.
///
/// Panics when the password is not set, so a test without its store fails and never passes by
/// returning early.
#[track_caller]
pub fn isolated_falkor() -> anyhow::Result<IsolatedFalkor> {
    match isolated_falkor_from(&|name| std::env::var(name).ok())? {
        Some(store) => Ok(store),
        None => panic!(
            "GOBBY_TEST_FALKOR_PASSWORD is not set: this test needs the isolated graph store"
        ),
    }
}

/// The isolated store from `lookup`, an environment reader. `Err` for a non-loopback host or a
/// refused port, checked before the password so a live address is always named; `Ok(None)` when the
/// password is unset or empty.
pub fn isolated_falkor_from(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> anyhow::Result<Option<IsolatedFalkor>> {
    let host = lookup("GOBBY_TEST_FALKOR_HOST").unwrap_or_else(|| ISOLATED_FALKOR_HOST.to_string());
    anyhow::ensure!(
        host == ISOLATED_FALKOR_HOST,
        "graph tests reach only the loopback isolated store; host {host} refused"
    );
    let port = match lookup("GOBBY_TEST_FALKOR_PORT") {
        None => ISOLATED_FALKOR_PORT,
        Some(raw) => raw
            .parse::<u16>()
            .map_err(|_| anyhow::anyhow!("GOBBY_TEST_FALKOR_PORT {raw} is not a port"))?,
    };
    anyhow::ensure!(
        !REFUSED_FALKOR_PORTS.contains(&port),
        "graph tests never reach the live stack; port {port} refused"
    );
    let Some(password) = lookup("GOBBY_TEST_FALKOR_PASSWORD").filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    Ok(Some(IsolatedFalkor {
        host,
        port,
        password,
    }))
}

/// A graph name unique to this call, so concurrent tests never share a graph. The counter keeps
/// two calls distinct when the clock returns the same nanoseconds twice.
pub fn unique_graph_name(prefix: &str) -> String {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}_{nanos}_{call}")
}
