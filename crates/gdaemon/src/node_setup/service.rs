//! User service definitions for a standalone node.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use thiserror::Error;

#[cfg(unix)]
mod control;
#[cfg(unix)]
mod paths;
#[cfg(unix)]
pub use control::{LingerStatus, ServiceInstallError};

/// Service manager controlling a node's user service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceBackend {
    Launchd,
    Systemd,
}

/// A rendered user service and its destination in the operator's home.
#[derive(Debug)]
pub struct NodeService {
    unit_path: PathBuf,
    contents: String,
    #[cfg(unix)]
    backend: ServiceBackend,
    #[cfg(unix)]
    log_dir: Option<PathBuf>,
}

#[derive(Debug, Error)]
pub enum ServiceDefinitionError {
    #[error("{0} must be an absolute path")]
    RelativePath(&'static str),
    #[error("{0} contains characters that cannot be represented in a node service definition")]
    InvalidText(&'static str),
}

impl NodeService {
    pub fn unit_path(&self) -> &Path {
        &self.unit_path
    }

    pub fn contents(&self) -> &str {
        &self.contents
    }

    /// Render a service using the operator's install-time environment.
    pub fn render(
        backend: ServiceBackend,
        user_home: &Path,
        gobby_home: &Path,
        install_path: &OsStr,
        home_override: Option<&OsStr>,
    ) -> Result<Self, ServiceDefinitionError> {
        absolute_path(user_home, "user home")?;
        absolute_path(gobby_home, "Gobby home")?;
        let daemon = gobby_home.join("bin/gdaemon");
        let daemon = service_text(daemon.as_os_str(), "daemon path")?;
        let install_path = service_text(install_path, "PATH")?;
        let home_override = home_override
            .map(|value| {
                absolute_path(Path::new(value), "GOBBY_HOME")?;
                service_text(value, "GOBBY_HOME")
            })
            .transpose()?;
        let (relative_unit, contents) = match backend {
            ServiceBackend::Launchd => {
                let log = gobby_home.join("logs/node.log");
                let log = service_text(log.as_os_str(), "node log path")?;
                (
                    "Library/LaunchAgents/com.gobby.node.plist",
                    launch_agent(daemon, log, install_path, home_override),
                )
            }
            ServiceBackend::Systemd => (
                ".config/systemd/user/gobby-node.service",
                systemd_unit(daemon, install_path, home_override)?,
            ),
        };
        Ok(Self {
            unit_path: user_home.join(relative_unit),
            contents,
            #[cfg(unix)]
            backend,
            #[cfg(unix)]
            log_dir: (backend == ServiceBackend::Launchd).then(|| gobby_home.join("logs")),
        })
    }
}

fn absolute_path(path: &Path, field: &'static str) -> Result<(), ServiceDefinitionError> {
    if !path.is_absolute() {
        return Err(ServiceDefinitionError::RelativePath(field));
    }
    Ok(())
}

fn service_text<'a>(
    value: &'a OsStr,
    field: &'static str,
) -> Result<&'a str, ServiceDefinitionError> {
    value
        .to_str()
        .filter(|text| {
            !text.chars().any(|character| {
                character.is_control() || matches!(character, '\u{fffe}' | '\u{ffff}')
            })
        })
        .ok_or(ServiceDefinitionError::InvalidText(field))
}

fn xml_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn launch_agent(
    daemon: &str,
    log: &str,
    install_path: &str,
    home_override: Option<&str>,
) -> String {
    let daemon = xml_text(daemon);
    let log = xml_text(log);
    let install_path = xml_text(install_path);
    let home_env = home_override.map_or_else(String::new, |home| {
        format!(
            "\n    <key>GOBBY_HOME</key><string>{}</string>",
            xml_text(home)
        )
    });
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.gobby.node</string>
  <key>ProgramArguments</key>
  <array>
    <string>{daemon}</string>
    <string>serve</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>{install_path}</string>{home_env}
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#
    )
}

fn systemd_quote(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

fn systemd_unit(
    daemon: &str,
    install_path: &str,
    home_override: Option<&str>,
) -> Result<String, ServiceDefinitionError> {
    // Follow the daemon unit's executable-path restrictions. The colon prefix
    // suppresses variable expansion, and quoting preserves a single executable token.
    if daemon.contains(['\'', '"', '\\']) {
        return Err(ServiceDefinitionError::InvalidText("daemon path"));
    }
    let command = systemd_quote(&format!(":{daemon}"));
    let path_env = systemd_quote(&format!("PATH={install_path}"));
    let home_env = home_override.map_or_else(String::new, |home| {
        format!(
            "Environment={}\n",
            systemd_quote(&format!("GOBBY_HOME={home}"))
        )
    });
    Ok(format!(
        "[Unit]\nDescription=Gobby Node\nAfter=network.target\n\n\
         [Service]\nExecStart={command} serve\nEnvironment={path_env}\n{home_env}\
         Restart=on-failure\nRestartSec=10\n\n\
         [Install]\nWantedBy=default.target\n"
    ))
}

#[cfg(all(test, unix))]
mod tests;
