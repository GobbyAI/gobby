//! Daemon URL resolution: one env-override contract plus unroutable-host
//! normalization, shared by every Gobby binary.
//!
//! Resolution order for [`daemon_url`]:
//! 1. `GOBBY_DAEMON_URL` — full base-URL override (trailing slashes are
//!    trimmed). Empty values are ignored.
//! 2. `GOBBY_PORT` — port-only override, dialed on loopback. Empty or
//!    unparseable values are ignored.
//! 3. `GOBBY_DAEMON_PORT` — deprecated alias for `GOBBY_PORT`.
//! 4. `bootstrap.yaml` `daemon_url` — explicit dial URL.
//! 5. `bootstrap.yaml` `bind_host`/`daemon_port` — advertised endpoint, with dial
//!    normalization applied.
//!
//! The Gobby daemon advertises a listen address in `bootstrap.yaml`, but
//! clients need a *dial* address. A local client always dials loopback:
//! wildcard addresses cannot be dialed, and the front door serves plaintext
//! only to loopback peers (a concrete non-loopback bind gets a same-port
//! loopback companion listener). This module applies that normalization
//! uniformly; [`crate::bootstrap`] returns the listen host the daemon binds.

use std::path::Path;

use crate::bootstrap::{
    DaemonEndpoint, read_daemon_endpoint, read_daemon_endpoint_at, read_selected_daemon_endpoint,
};

/// Compose the daemon dial URL from env overrides and the default bootstrap path.
///
/// This is the resolver all Gobby binaries share: `GOBBY_DAEMON_URL` wins,
/// then `GOBBY_PORT`, then `GOBBY_DAEMON_PORT`, then the `bootstrap.yaml`
/// endpoint.
/// Wrong-typed bootstrap `daemon_url` values return a configuration error.
/// Environment overrides bypass bootstrap parsing; null/blank URLs are absent.
pub fn daemon_url() -> anyhow::Result<String> {
    if let Some(url) = process_override() {
        return Ok(url);
    }
    Ok(endpoint_to_url(&read_daemon_endpoint()?))
}

/// Resolve a runtime file with the normal environment override precedence.
/// Explicit selections surface unreadable or malformed files.
pub fn daemon_url_for_bootstrap(path: &Path, explicitly_selected: bool) -> anyhow::Result<String> {
    if let Some(url) = process_override() {
        return Ok(url);
    }
    let endpoint = if explicitly_selected {
        read_selected_daemon_endpoint(path)?
    } else {
        read_daemon_endpoint_at(path)?
    };
    Ok(endpoint_to_url(&endpoint))
}

/// Resolve the daemon address for a child receiving a root runtime selection.
pub fn daemon_url_for_runtime() -> anyhow::Result<String> {
    match std::env::var_os(crate::bootstrap::BOOTSTRAP_PATH_ENV) {
        Some(path) => daemon_url_for_bootstrap(Path::new(&path), true),
        None => daemon_url(),
    }
}

fn process_override() -> Option<String> {
    env_override(
        std::env::var("GOBBY_DAEMON_URL").ok().as_deref(),
        std::env::var("GOBBY_PORT").ok().as_deref(),
        std::env::var("GOBBY_DAEMON_PORT").ok().as_deref(),
    )
}

/// Compose the daemon dial URL from a specific bootstrap file path.
///
/// Env overrides do not apply — an explicit path is already an override.
/// Exposed for tests and for callers that know the path explicitly.
pub fn daemon_url_at(path: &Path) -> anyhow::Result<String> {
    Ok(endpoint_to_url(&read_daemon_endpoint_at(path)?))
}

/// Apply the env-override contract: a non-empty `GOBBY_DAEMON_URL` beats a
/// parseable `GOBBY_PORT`, which beats the deprecated `GOBBY_DAEMON_PORT`
/// alias. Ignoring empty/garbage values keeps a stray `GOBBY_PORT=""` from
/// masking the bootstrap.yaml endpoint.
fn env_override(
    url: Option<&str>,
    port: Option<&str>,
    daemon_port_alias: Option<&str>,
) -> Option<String> {
    if let Some(url) = url {
        let url = url.trim();
        if !url.is_empty() {
            return Some(url.trim_end_matches('/').to_string());
        }
    }
    port_override(port).or_else(|| port_override(daemon_port_alias))
}

fn port_override(port: Option<&str>) -> Option<String> {
    port?
        .trim()
        .parse::<u16>()
        .ok()
        .map(|port| format!("http://127.0.0.1:{port}"))
}

fn endpoint_to_url(endpoint: &DaemonEndpoint) -> String {
    if let Some(url) = endpoint.daemon_url.as_deref() {
        return url.trim_end_matches('/').to_string();
    }
    local_daemon_url(&endpoint.host, endpoint.port)
}

/// Dial the local daemon's bind address without applying client URL overrides.
pub fn local_daemon_url(bind_host: &str, port: u16) -> String {
    let host = dial_host(bind_host);
    format!("http://{host}:{port}")
}

/// Map a listen host to a dial host, always loopback.
///
/// Local clients dial the front door over loopback whatever `bind_host`
/// names, because only loopback peers are served in plaintext. A concrete
/// IPv6 bind dials `[::1]`. A loopback IPv4 bind gets no companion listener,
/// so it dials its own address. Wildcards (`::`, `::0`, `[::]`), other IPv4,
/// hostnames and empty hosts dial `127.0.0.1`.
fn dial_host(host: &str) -> String {
    match host.trim() {
        "::" | "::0" | "[::]" => "127.0.0.1".to_owned(),
        host if host.contains(':') => "[::1]".to_owned(),
        host if host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback()) =>
        {
            host.to_owned()
        }
        _ => "127.0.0.1".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::read_hub_database_bootstrap_file;
    use std::fs;
    use tempfile::tempdir;

    fn write_bootstrap(contents: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("bootstrap.yaml");
        fs::write(&path, contents).unwrap();
        (dir, path)
    }

    #[test]
    fn default_url_when_file_missing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nope.yaml");
        assert_eq!(daemon_url_at(&path).unwrap(), "http://127.0.0.1:60887");
    }

    #[test]
    fn wrong_typed_bootstrap_daemon_url_fails_closed() {
        for value in ["123", "1.5", "true", "[http://localhost:61234]", "{url: x}"] {
            let (_dir, path) =
                write_bootstrap(&format!("daemon_url: {value}\ndaemon_port: 61234\n"));
            assert_eq!(
                daemon_url_at(&path).unwrap_err().to_string(),
                "daemon_url must be a string",
                "{value}"
            );
        }
    }

    #[test]
    fn null_and_blank_bootstrap_daemon_url_are_absent() {
        for value in ["null", "''", "'   '"] {
            let (_dir, path) =
                write_bootstrap(&format!("daemon_url: {value}\ndaemon_port: 61234\n"));
            assert_eq!(
                daemon_url_at(&path).unwrap(),
                "http://127.0.0.1:61234",
                "{value}"
            );
        }
    }

    #[test]
    fn wildcard_ipv4_normalizes_to_loopback() {
        let (_dir, path) = write_bootstrap("daemon_port: 60887\nbind_host: 0.0.0.0\n");
        assert_eq!(daemon_url_at(&path).unwrap(), "http://127.0.0.1:60887");
    }

    #[test]
    fn wildcard_ipv6_normalizes_to_loopback() {
        let (_dir, path) = write_bootstrap(
            r#"daemon_port: 60887
bind_host: "::"
"#,
        );
        assert_eq!(daemon_url_at(&path).unwrap(), "http://127.0.0.1:60887");
    }

    #[test]
    fn wildcard_ipv6_zero_normalizes_to_loopback() {
        let (_dir, path) = write_bootstrap(
            r#"daemon_port: 60887
bind_host: "::0"
"#,
        );
        assert_eq!(daemon_url_at(&path).unwrap(), "http://127.0.0.1:60887");
    }

    #[test]
    fn localhost_normalizes_to_numeric_loopback() {
        let (_dir, path) = write_bootstrap("daemon_port: 60887\nbind_host: localhost\n");
        assert_eq!(daemon_url_at(&path).unwrap(), "http://127.0.0.1:60887");
        assert_eq!(dial_host("LOCALHOST"), "127.0.0.1");
    }

    /// Mirrors `tests/utils/test_daemon_url.py::test_dial_host_is_always_loopback`.
    #[test]
    fn dial_host_is_always_loopback() {
        for (host, expected) in [
            ("0.0.0.0", "127.0.0.1"),
            ("localhost", "127.0.0.1"),
            ("127.0.0.1", "127.0.0.1"),
            ("127.0.0.2", "127.0.0.2"),
            ("10.0.0.5", "127.0.0.1"),
            ("hub.example.test", "127.0.0.1"),
            ("2001:db8::1", "[::1]"),
            ("[2001:db8::1]", "[::1]"),
            ("::1", "[::1]"),
        ] {
            assert_eq!(dial_host(host), expected, "{host}");
            let (_dir, path) =
                write_bootstrap(&format!("daemon_port: 61234\nbind_host: \"{host}\"\n"));
            assert_eq!(
                daemon_url_at(&path).unwrap(),
                format!("http://{expected}:61234"),
                "{host}"
            );
            let (_dir, explicit) = write_bootstrap(&format!(
                "daemon_url: https://hub.example.test:7443\nbind_host: \"{host}\"\n"
            ));
            assert_eq!(
                daemon_url_at(&explicit).unwrap(),
                "https://hub.example.test:7443"
            );
        }
    }

    /// A loopback host is dialed as the text that was classified, with whitespace and either
    /// bracket stripped, because that is the address the daemon binds. Python's
    /// `bootstrap_from_mapping` stores that text (`src/gobby/config/bootstrap.py:244`, `:299-308`)
    /// and `endpoint_to_url` dials it (`src/gobby/utils/daemon_url.py:73-96`). Every answer is
    /// Python 3.14.3's for the same bind host and port: `resolve_daemon_url`, then the
    /// `bind_host` that `load_bootstrap` stores, which is the host the daemon binds.
    #[test]
    fn loopback_bind_host_is_dialed_as_it_was_classified() {
        let python = [r#""[127.0.0.2]""#, r#""\x1c127.0.0.2\x1f""#].map(|yaml| {
            let (dialed, stored) = ("http://127.0.0.2:61234", "127.0.0.2");
            (yaml, dialed.to_owned(), stored.to_owned())
        });
        let native = python.clone().map(|(yaml, ..)| {
            let (_dir, path) = write_bootstrap(&format!("daemon_port: 61234\nbind_host: {yaml}\n"));
            let bootstrap = read_hub_database_bootstrap_file(&path).unwrap().unwrap();
            (yaml, daemon_url_at(&path).unwrap(), bootstrap.bind_host)
        });
        assert_eq!(native, python);
    }

    #[test]
    fn bootstrap_daemon_url_beats_host_and_port() {
        let (_dir, path) = write_bootstrap(
            "daemon_url: 'http://gobby.example.test:62000/'\n\
             daemon_port: 61234\n\
             bind_host: 10.0.0.5\n",
        );
        assert_eq!(
            daemon_url_at(&path).unwrap(),
            "http://gobby.example.test:62000"
        );
    }

    #[test]
    fn bare_ipv6_literal_is_bracketed() {
        let (_dir, path) = write_bootstrap(
            r#"daemon_port: 61234
bind_host: "::1"
"#,
        );
        assert_eq!(daemon_url_at(&path).unwrap(), "http://[::1]:61234");
    }

    #[test]
    fn bracketed_ipv6_literal_passes_through() {
        let (_dir, path) = write_bootstrap(
            r#"daemon_port: 61234
bind_host: "[::1]"
"#,
        );
        assert_eq!(daemon_url_at(&path).unwrap(), "http://[::1]:61234");
    }

    #[test]
    fn env_override_url_beats_port() {
        assert_eq!(
            env_override(Some("http://override.invalid:1234"), Some("61999"), None),
            Some("http://override.invalid:1234".to_string())
        );
    }

    #[test]
    fn env_override_url_trims_trailing_slashes() {
        assert_eq!(
            env_override(Some("http://override.invalid:1234/"), None, None),
            Some("http://override.invalid:1234".to_string())
        );
    }

    #[test]
    fn env_override_empty_url_falls_back_to_port() {
        assert_eq!(
            env_override(Some(""), Some("61999"), None),
            Some("http://127.0.0.1:61999".to_string())
        );
    }

    #[test]
    fn env_override_port_beats_deprecated_alias() {
        assert_eq!(
            env_override(None, Some("61999"), Some("62000")),
            Some("http://127.0.0.1:61999".to_string())
        );
    }

    #[test]
    fn env_override_honors_deprecated_daemon_port_alias() {
        assert_eq!(
            env_override(None, None, Some("62000")),
            Some("http://127.0.0.1:62000".to_string())
        );
    }

    #[test]
    fn env_override_ignores_unparseable_or_empty_port() {
        assert_eq!(env_override(None, Some("not-a-port"), None), None);
        assert_eq!(env_override(None, Some(""), None), None);
        assert_eq!(env_override(None, None, Some("")), None);
        assert_eq!(env_override(None, Some("70000"), None), None);
    }

    #[test]
    fn env_override_absent_returns_none() {
        assert_eq!(env_override(None, None, None), None);
    }

    #[test]
    fn daemon_url_honors_env_contract_over_bootstrap() {
        let _lock = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved: Vec<(&str, Option<std::ffi::OsString>)> = [
            "GOBBY_DAEMON_URL",
            "GOBBY_PORT",
            "GOBBY_DAEMON_PORT",
            "GOBBY_HOME",
        ]
        .map(|name| (name, std::env::var_os(name)))
        .into();

        let dir = tempdir().unwrap();
        fs::write(dir.path().join("bootstrap.yaml"), "daemon_url: 123\n").unwrap();
        // SAFETY: env mutation is serialized through TEST_ENV_LOCK and
        // restored before the lock is released.
        unsafe {
            std::env::set_var("GOBBY_HOME", dir.path());
            std::env::set_var("GOBBY_DAEMON_URL", "http://override.invalid:1234/");
            std::env::set_var("GOBBY_PORT", "61999");
            std::env::set_var("GOBBY_DAEMON_PORT", "62000");
        }
        let with_url = daemon_url().unwrap();
        // SAFETY: as above.
        unsafe { std::env::remove_var("GOBBY_DAEMON_URL") };
        let with_port = daemon_url().unwrap();
        // SAFETY: as above.
        unsafe { std::env::remove_var("GOBBY_PORT") };
        let with_deprecated_port_alias = daemon_url().unwrap();
        // SAFETY: as above.
        unsafe { std::env::remove_var("GOBBY_DAEMON_PORT") };
        let wrong_type = daemon_url().unwrap_err().to_string();
        fs::write(
            dir.path().join("bootstrap.yaml"),
            "daemon_url: http://bootstrap.invalid:61111/\n",
        )
        .unwrap();
        let from_bootstrap = daemon_url().unwrap();

        // SAFETY: still holding TEST_ENV_LOCK; restores the original values.
        unsafe {
            for (name, value) in saved {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }

        assert_eq!(with_url, "http://override.invalid:1234");
        assert_eq!(with_port, "http://127.0.0.1:61999");
        assert_eq!(with_deprecated_port_alias, "http://127.0.0.1:62000");
        assert_eq!(wrong_type, "daemon_url must be a string");
        assert_eq!(from_bootstrap, "http://bootstrap.invalid:61111");
    }
}
