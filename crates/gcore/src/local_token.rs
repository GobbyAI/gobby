use std::path::Path;

use anyhow::Context as _;

pub const AUTHORIZATION_HEADER: &str = "Authorization";
pub const AGENT_API_TOKEN_ENV: &str = "GOBBY_AGENT_API_TOKEN";

pub fn read_api_key_at(gobby_home: &Path) -> anyhow::Result<String> {
    read_bootstrap_api_key(&crate::bootstrap::bootstrap_path_in(gobby_home))
}

pub fn read_bootstrap_api_key(path: &Path) -> anyhow::Result<String> {
    crate::bootstrap::read_hub_database_bootstrap_file(path)
        .with_context(|| format!("cannot read API key bootstrap at {}", path.display()))?
        .and_then(|bootstrap| bootstrap.api_key)
        .with_context(|| {
            format!(
                "missing API key in {}; run `gobby auth login`",
                path.display()
            )
        })
}

pub fn read_api_key() -> anyhow::Result<String> {
    read_api_key_for(&crate::gobby_home()?)
}

/// Resolve the credential for a native child receiving a root runtime selection.
pub fn read_api_key_for_runtime() -> anyhow::Result<String> {
    let path = crate::bootstrap::runtime_bootstrap_path(&crate::gobby_home()?);
    read_api_key_for_bootstrap(&path)
}

/// Resolve the daemon credential for an explicit Gobby home.
///
/// Sandboxed agent runs deny the operator token file; the run-scoped
/// capability in the environment is their only daemon credential. Callers that
/// already know the home must go through here rather than
/// [`read_api_key_at`], or an agent whose home legitimately carries no
/// token file sends an unauthenticated request and the daemon answers 401.
pub fn read_api_key_for(gobby_home: &Path) -> anyhow::Result<String> {
    read_api_key_for_bootstrap(&crate::bootstrap::bootstrap_path_in(gobby_home))
}

/// Resolve the credential using the selected file after the managed sources.
pub fn read_api_key_for_bootstrap(path: &Path) -> anyhow::Result<String> {
    if let Some(token) = managed_api_token()? {
        return Ok(token);
    }
    if let Some(token) = agent_api_token_from_env() {
        return Ok(token);
    }
    if std::env::var_os("GOBBY_MANAGED_EXECUTION_BOOTSTRAP").is_some() {
        anyhow::bail!("managed capability is unavailable");
    }
    read_bootstrap_api_key(path)
}

pub(crate) fn managed_token_at(
    path: &Path,
    execution_id: Option<&str>,
    session_id: Option<&str>,
    project_id: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let invalid = || anyhow::anyhow!("managed capability envelope is unavailable or invalid");
    let file = std::fs::File::open(path).map_err(|_| invalid())?;
    let metadata = file.metadata().map_err(|_| invalid())?;
    if !metadata.is_file() {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(invalid());
        }
    }
    let value: serde_json::Value = serde_json::from_reader(file).map_err(|_| invalid())?;
    let object = value.as_object().ok_or_else(invalid)?;
    let Some(token) = object.get("managed_api_token") else {
        return Ok(None);
    };
    let token = token
        .as_str()
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(invalid)?;
    let principal = object
        .get("principal")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(invalid)?;
    let execution_id = execution_id
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid)?;
    if principal
        .get("execution_id")
        .and_then(serde_json::Value::as_str)
        != Some(execution_id)
    {
        return Err(invalid());
    }
    for (key, expected) in [("session_id", session_id), ("project_id", project_id)] {
        if let Some(expected) = expected.filter(|value| !value.is_empty())
            && principal.get(key).and_then(serde_json::Value::as_str) != Some(expected)
        {
            return Err(invalid());
        }
    }
    Ok(Some(token.trim().to_owned()))
}

pub(crate) fn managed_api_token() -> anyhow::Result<Option<String>> {
    let Some(path) = std::env::var_os("GOBBY_MANAGED_EXECUTION_BOOTSTRAP") else {
        return Ok(None);
    };
    let run = std::env::var("GOBBY_AGENT_RUN_ID")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let execution = std::env::var("GOBBY_MANAGED_EXECUTION_ID")
        .ok()
        .filter(|value| !value.trim().is_empty());
    if run.is_some() && execution.is_some() {
        anyhow::bail!("managed capability envelope owner is ambiguous");
    }
    managed_token_at(
        Path::new(&path),
        run.as_deref().or(execution.as_deref()).map(str::trim),
        std::env::var("GOBBY_SESSION_ID")
            .ok()
            .as_deref()
            .map(str::trim),
        std::env::var("GOBBY_PROJECT_ID")
            .ok()
            .as_deref()
            .map(str::trim),
    )
}

fn agent_api_token_from_env() -> Option<String> {
    let value = std::env::var(AGENT_API_TOKEN_ENV).ok()?;
    let value = value.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

pub fn authorization_bearer(token: &str) -> String {
    format!("Bearer {token}")
}

/// The managed credential source refused the request.
#[derive(Debug, PartialEq, Eq)]
pub enum DaemonAuthUnavailable {
    /// The managed bootstrap credential could not be read.
    Unavailable,
    /// A managed execution or identified session has no usable credential.
    MissingCredential,
}

/// Read headers for an owner request using the daemon's startup-bound bootstrap.
pub fn read_daemon_auth_headers(
    bootstrap_path: &Path,
) -> Result<Vec<(&'static str, String)>, DaemonAuthUnavailable> {
    let managed_token = managed_api_token().map_err(|_| DaemonAuthUnavailable::Unavailable)?;
    let identity_headers = [
        ("GOBBY_SESSION_ID", "X-Gobby-Session-Id"),
        ("GOBBY_PROJECT_ID", "X-Gobby-Caller-Project-Id"),
        ("GOBBY_AGENT_RUN_ID", "X-Gobby-Agent-Run-Id"),
        ("GOBBY_MANAGED_EXECUTION_ID", "X-Gobby-Managed-Execution-Id"),
    ]
    .into_iter()
    .filter_map(|(variable, header)| {
        let value = std::env::var(variable).ok()?;
        let value = value.trim();
        (!value.is_empty()).then(|| (header, value.to_owned()))
    });
    daemon_auth_headers_from(
        managed_token,
        agent_api_token_from_env(),
        std::env::var_os("GOBBY_MANAGED_EXECUTION_BOOTSTRAP").is_some(),
        identity_headers,
        || {
            read_bootstrap_api_key(bootstrap_path)
                .ok()
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty())
        },
    )
}

fn daemon_auth_headers_from(
    managed_token: Option<String>,
    agent_token: Option<String>,
    managed_bootstrap_declared: bool,
    identity_headers: impl IntoIterator<Item = (&'static str, String)>,
    read_startup_key: impl FnOnce() -> Option<String>,
) -> Result<Vec<(&'static str, String)>, DaemonAuthUnavailable> {
    if let Some(token) = managed_token.or(agent_token) {
        let mut headers = vec![(AUTHORIZATION_HEADER, authorization_bearer(&token))];
        headers.extend(identity_headers);
        return Ok(headers);
    }
    if managed_bootstrap_declared
        || identity_headers.into_iter().any(|(name, _)| {
            matches!(
                name,
                "X-Gobby-Session-Id" | "X-Gobby-Agent-Run-Id" | "X-Gobby-Managed-Execution-Id"
            )
        })
    {
        return Err(DaemonAuthUnavailable::MissingCredential);
    }
    Ok(read_startup_key()
        .map(|token| vec![(AUTHORIZATION_HEADER, authorization_bearer(&token))])
        .unwrap_or_default())
}

pub fn apply_bearer_header(request: ureq::Request) -> ureq::Request {
    let token = read_api_key().ok();
    apply_bearer_header_with_token(request, token.as_deref())
}

pub fn apply_bearer_header_with_token(
    request: ureq::Request,
    token: Option<&str>,
) -> ureq::Request {
    match token {
        Some(token) => request.set(AUTHORIZATION_HEADER, &authorization_bearer(token)),
        None => request,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn history_owner_prefers_the_managed_capability_and_keeps_its_identity() {
        use std::cell::Cell;

        let startup_read = Cell::new(false);
        let headers = super::daemon_auth_headers_from(
            Some("fixture-managed".to_owned()),
            Some("fixture-agent".to_owned()),
            true,
            [("X-Gobby-Session-Id", "fixture-session".to_owned())],
            || {
                startup_read.set(true);
                Some("fixture-machine".to_owned())
            },
        )
        .expect("the managed capability supplies the history owner credential");

        assert_eq!(
            headers,
            [
                ("Authorization", "Bearer fixture-managed".to_owned()),
                ("X-Gobby-Session-Id", "fixture-session".to_owned()),
            ],
        );
        assert!(!startup_read.get());
    }

    #[test]
    fn history_owner_uses_the_agent_token_when_the_envelope_has_none() {
        let headers = super::daemon_auth_headers_from(
            None,
            Some("fixture-agent".to_owned()),
            true,
            [("X-Gobby-Session-Id", "fixture-session".to_owned())],
            || Some("fixture-machine".to_owned()),
        )
        .expect("the agent token supplies the history owner credential");

        assert_eq!(
            headers,
            [
                ("Authorization", "Bearer fixture-agent".to_owned()),
                ("X-Gobby-Session-Id", "fixture-session".to_owned()),
            ],
        );
    }

    #[test]
    fn history_owner_refuses_missing_managed_credentials_before_reading_the_startup_key() {
        use std::cell::Cell;

        let startup_read = Cell::new(false);
        let result = super::daemon_auth_headers_from(None, None, true, [], || {
            startup_read.set(true);
            Some("fixture-machine".to_owned())
        });

        assert!(result.is_err());
        assert!(!startup_read.get());
    }

    #[test]
    fn history_owner_refuses_identity_without_a_token_before_reading_the_startup_key() {
        use std::cell::Cell;

        for header in [
            "X-Gobby-Session-Id",
            "X-Gobby-Agent-Run-Id",
            "X-Gobby-Managed-Execution-Id",
        ] {
            let startup_read = Cell::new(false);
            let result = super::daemon_auth_headers_from(
                None,
                None,
                false,
                [(header, "fixture-identity".to_owned())],
                || {
                    startup_read.set(true);
                    Some("fixture-machine".to_owned())
                },
            );

            assert!(!startup_read.get(), "startup key read for {header}");
            assert_eq!(result, Err(super::DaemonAuthUnavailable::MissingCredential));
        }
    }

    #[test]
    fn history_owner_uses_the_startup_key_without_agent_identity() {
        let headers = super::daemon_auth_headers_from(None, None, false, [], || {
            Some("fixture-machine".to_owned())
        })
        .expect("the startup key is available");

        assert_eq!(
            headers,
            [("Authorization", "Bearer fixture-machine".to_owned())]
        );
    }

    #[test]
    fn history_owner_without_a_startup_key_can_send_no_credential() {
        let headers = super::daemon_auth_headers_from(None, None, false, [], || None)
            .expect("an unspawned daemon may send no credential");

        assert!(headers.is_empty());
    }

    #[test]
    fn bootstrap_api_key_is_read_fresh() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("bootstrap.yaml");
        std::fs::write(&path, "api_key: first-key\n")?;
        assert!(super::read_api_key_at(home.path())? == "first-key");
        std::fs::write(&path, "api_key: second-key\n")?;
        assert!(super::read_api_key_at(home.path())? == "second-key");
        for contents in [
            "api_key: ''\n",
            "api_key: null\n",
            "api_key: 42\n",
            "not: [valid",
        ] {
            std::fs::write(&path, contents)?;
            assert!(super::read_api_key_at(home.path()).is_err(), "{contents}");
        }
        std::fs::remove_file(&path)?;
        let error = super::read_api_key_at(home.path())
            .err()
            .unwrap_or_else(|| panic!("missing bootstrap"));
        assert!(error.to_string().contains("bootstrap"));
        Ok(())
    }
    use super::*;

    fn set_env(name: &str, value: Option<&str>) {
        // SAFETY: callers hold TEST_ENV_LOCK while mutating and restoring
        // the process environment.
        match value {
            Some(value) => unsafe { std::env::set_var(name, value) },
            None => unsafe { std::env::remove_var(name) },
        }
    }

    struct ManagedBootstrapGuard(Option<std::ffi::OsString>);

    impl ManagedBootstrapGuard {
        fn clear() -> Self {
            let saved = std::env::var_os("GOBBY_MANAGED_EXECUTION_BOOTSTRAP");
            // SAFETY: callers hold TEST_ENV_LOCK until after this guard drops.
            unsafe { std::env::remove_var("GOBBY_MANAGED_EXECUTION_BOOTSTRAP") };
            Self(saved)
        }
    }

    impl Drop for ManagedBootstrapGuard {
        fn drop(&mut self) {
            // SAFETY: the caller still holds TEST_ENV_LOCK during restoration.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("GOBBY_MANAGED_EXECUTION_BOOTSTRAP", value),
                    None => std::env::remove_var("GOBBY_MANAGED_EXECUTION_BOOTSTRAP"),
                }
            }
        }
    }

    #[test]
    fn env_capability_preferred() -> anyhow::Result<()> {
        let _lock = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _managed_bootstrap = ManagedBootstrapGuard::clear();
        let home = tempfile::tempdir()?;
        let saved_token = std::env::var(AGENT_API_TOKEN_ENV).ok();
        let saved_home = std::env::var("GOBBY_HOME").ok();
        set_env(
            "GOBBY_HOME",
            Some(home.path().to_str().expect("utf-8 tempdir")),
        );

        // Env capability wins over the bootstrap API key.
        std::fs::write(home.path().join("bootstrap.yaml"), "api_key: file-token\n")?;
        set_env(AGENT_API_TOKEN_ENV, Some(" env-token "));
        assert!(read_api_key()? == "env-token");

        // Empty or whitespace-only env falls back to bootstrap.
        set_env(AGENT_API_TOKEN_ENV, Some("   "));
        assert!(read_api_key()? == "file-token");
        set_env(AGENT_API_TOKEN_ENV, None);
        assert!(read_api_key()? == "file-token");

        // Both absent: fail with login guidance.
        std::fs::remove_file(home.path().join("bootstrap.yaml"))?;
        let err = read_api_key()
            .err()
            .unwrap_or_else(|| panic!("no credential available"));
        assert!(err.to_string().contains("missing API key"));

        set_env(AGENT_API_TOKEN_ENV, saved_token.as_deref());
        set_env("GOBBY_HOME", saved_home.as_deref());
        Ok(())
    }

    #[test]
    fn env_capability_preferred_for_an_explicit_home() -> anyhow::Result<()> {
        // A sandboxed agent's home legitimately carries no bootstrap API key. Callers
        // that pass the home explicitly must still honor the run-scoped
        // capability, or the daemon answers 401 (#19458).
        let _lock = crate::config::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _managed_bootstrap = ManagedBootstrapGuard::clear();
        let home = tempfile::tempdir()?;
        let saved_token = std::env::var(AGENT_API_TOKEN_ENV).ok();

        set_env(AGENT_API_TOKEN_ENV, Some(" env-token "));
        assert!(read_api_key_for(home.path())? == "env-token");

        set_env(AGENT_API_TOKEN_ENV, None);
        let err = read_api_key_for(home.path())
            .err()
            .unwrap_or_else(|| panic!("no credential available"));
        assert!(err.to_string().contains("missing API key"));

        std::fs::write(home.path().join("bootstrap.yaml"), "api_key: file-token\n")?;
        assert!(read_api_key_for(home.path())? == "file-token");

        set_env(AGENT_API_TOKEN_ENV, saved_token.as_deref());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn managed_envelope_token_is_fresh_private_and_owned() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("grant.json");
        let write = |token: &str| -> anyhow::Result<()> {
            std::fs::write(
                &path,
                serde_json::to_vec(&serde_json::json!({
                    "managed_api_token": token,
                    "principal": {"kind":"agent_run", "execution_id":"run", "session_id":"seat", "project_id":"project"}
                }))?,
            )?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(())
        };
        write("first")?;
        assert!(
            managed_token_at(&path, Some("run"), Some("seat"), Some("project"))?
                == Some("first".to_owned())
        );
        write("renewed")?;
        assert!(
            managed_token_at(&path, Some("run"), Some("seat"), Some("project"))?
                == Some("renewed".to_owned())
        );
        assert!(managed_token_at(&path, Some("other"), Some("seat"), Some("project")).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))?;
        assert!(managed_token_at(&path, Some("run"), Some("seat"), Some("project")).is_err());
        Ok(())
    }
}
