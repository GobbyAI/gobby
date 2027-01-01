use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::io::Read;
use std::path::{Path, PathBuf};

use gobby_core::bootstrap::BOOTSTRAP_PATH_ENV;
use gobby_core::pid_file::{SERVICE_LAUNCH_ENV, SERVICE_NONCE_ENV};

use super::{Backend, ServicePaths};

pub(super) fn render(
    backend: Backend,
    paths: &ServicePaths,
    daemon: &Path,
    search_path: &OsStr,
) -> io::Result<String> {
    let parent = daemon
        .parent()
        .filter(|_| daemon.is_absolute())
        .ok_or_else(invalid_value)?;
    let search = std::env::join_paths(
        std::iter::once(parent.to_path_buf()).chain(
            std::env::split_paths(search_path)
                .filter(|entry| !search_path.is_empty() && entry != parent),
        ),
    )
    .map_err(|_| invalid_value())?;
    let log = paths.gobby_home.join("logs/runtime.log");
    let nonce = paths.gobby_home.join("gobby.pid.service-nonce");
    let mut values = vec![
        ("HOME", path_text(&paths.home)?),
        ("PATH", text(&search)?),
        ("GOBBY_HOME", path_text(&paths.gobby_home)?),
        (SERVICE_LAUNCH_ENV, "1"),
        (SERVICE_NONCE_ENV, path_text(&nonce)?),
    ];
    if let Some(path) = &paths.config_path {
        values.push((BOOTSTRAP_PATH_ENV, path_text(path)?));
    }
    let daemon = path_text(daemon)?;
    let log = path_text(&log)?;
    match backend {
        Backend::Launchd => Ok(plist(daemon, log, &values)),
        Backend::Systemd => systemd(daemon, log, &values),
    }
}

fn text(value: &OsStr) -> io::Result<&str> {
    value
        .to_str()
        .filter(|s| {
            !s.chars()
                .any(|ch| ch.is_control() || matches!(ch, '\u{fffe}' | '\u{ffff}'))
        })
        .ok_or_else(invalid_value)
}

fn path_text(path: &Path) -> io::Result<&str> {
    if !path.is_absolute() {
        return Err(invalid_value());
    }
    text(path.as_os_str())
}

pub(super) fn invalid_value() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "A service path or environment value cannot be represented.",
    )
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn plist(daemon: &str, log: &str, values: &[(&str, &str)]) -> String {
    let daemon = xml(daemon);
    let log = xml(log);
    let home = xml(values[0].1);
    let env = values
        .iter()
        .map(|(key, value)| format!("    <key>{key}</key><string>{}</string>\n", xml(value)))
        .collect::<String>();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         <key>Label</key><string>com.gobby.daemon</string>\n\
         <key>ProgramArguments</key><array><string>{daemon}</string><string>serve</string></array>\n\
         <key>WorkingDirectory</key><string>{home}</string>\n\
         <key>EnvironmentVariables</key><dict>\n{env}</dict>\n\
         <key>RunAtLoad</key><true/>\n\
         <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
         <key>ThrottleInterval</key><integer>10</integer>\n\
         <key>ProcessType</key><string>Interactive</string>\n\
         <key>ExitTimeOut</key><integer>60</integer>\n\
         <key>AbandonProcessGroup</key><false/>\n\
         <key>StandardOutPath</key><string>{log}</string>\n\
         <key>StandardErrorPath</key><string>{log}</string>\n\
         </dict></plist>\n"
    )
}

fn quoted(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}

fn scalar(path: &str) -> io::Result<String> {
    if path.ends_with('\\') || path.trim_end() != path {
        return Err(invalid_value());
    }
    Ok(path.replace('%', "%%"))
}

fn systemd(daemon: &str, log: &str, values: &[(&str, &str)]) -> io::Result<String> {
    if daemon.contains(['\'', '"', '\\']) {
        return Err(invalid_value());
    }
    // The colon disables environment substitution. The executable itself still
    // expands systemd specifiers, so quote its complete token and double percent signs.
    let daemon = quoted(&format!(":{daemon}"));
    let home = scalar(values[0].1)?;
    let log = scalar(log)?;
    let writable = quoted(values[2].1);
    let env = values
        .iter()
        .map(|(key, value)| format!("Environment={}\n", quoted(&format!("{key}={value}"))))
        .collect::<String>();
    Ok(format!(
        "[Unit]\nDescription=Gobby Daemon - fleet management for AI coding agents\n\
         After=network.target\nStartLimitIntervalSec=60\nStartLimitBurst=3\n\
         \n[Service]\nType=simple\nExecStart={daemon} serve\nWorkingDirectory={home}\n{env}\
         Restart=on-failure\nRestartSec=10\n\
         StandardOutput=append:{log}\nStandardError=append:{log}\n\
         NoNewPrivileges=yes\nPrivateTmp=yes\nProtectSystem=strict\nReadWritePaths={writable}\n\
         \n[Install]\nWantedBy=default.target\n"
    ))
}

#[derive(Default)]
pub(super) struct UnitHome {
    home: Option<String>,
    gobby_home: Option<String>,
    nonce_file: Option<String>,
    bootstrap: Option<String>,
}

impl UnitHome {
    pub(super) fn assignment(&mut self, key: &str, value: String) -> io::Result<()> {
        let slot = match key {
            "HOME" => &mut self.home,
            "GOBBY_HOME" => &mut self.gobby_home,
            SERVICE_NONCE_ENV => &mut self.nonce_file,
            BOOTSTRAP_PATH_ENV => &mut self.bootstrap,
            _ => return Ok(()),
        };
        if !Path::new(&value).is_absolute() || value.chars().any(char::is_control) || slot.is_some()
        {
            return Err(invalid_value());
        }
        *slot = Some(value);
        Ok(())
    }

    pub(super) fn bootstrap_path(&self, pid_file: &Path) -> PathBuf {
        self.bootstrap
            .as_ref()
            .map_or_else(|| pid_file.with_file_name("bootstrap.yaml"), PathBuf::from)
    }

    pub(super) fn pid_file(&self, paths: &ServicePaths) -> io::Result<PathBuf> {
        let configured = self
            .gobby_home
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                self.home
                    .as_deref()
                    .map_or(paths.home.as_path(), Path::new)
                    .join(".gobby")
            });
        let resolve =
            |path: &Path| gobby_core::deployment::resolve_links(path).map_err(|_| invalid_value());
        if !paths.gobby_home.is_absolute() {
            return Err(invalid_value());
        }
        if resolve(&configured)? != resolve(&paths.gobby_home)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the Gobby service belongs to another Gobby home",
            ));
        }
        let Some(nonce) = &self.nonce_file else {
            return Ok(configured.join("gobby.pid"));
        };
        let nonce = Path::new(nonce);
        let parent = nonce.parent().ok_or_else(invalid_value)?;
        if nonce.file_name() != Some(OsStr::new("gobby.pid.service-nonce"))
            || resolve(parent)? != resolve(&configured)?
        {
            return Err(invalid_value());
        }
        // The reservation protocol compares the path spelling passed by the manager.
        Ok(parent.join("gobby.pid"))
    }
}

pub(super) fn is_home_setting(key: &str) -> bool {
    matches!(
        key,
        "HOME" | "GOBBY_HOME" | SERVICE_NONCE_ENV | BOOTSTRAP_PATH_ENV
    )
}

pub(super) fn read_unit(path: &Path) -> io::Result<Option<String>> {
    const MAX_SIZE: u64 = 64 * 1024;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > MAX_SIZE {
        return Err(invalid_value());
    }
    use std::os::unix::fs::OpenOptionsExt;
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(invalid_value());
    }
    let mut content = String::new();
    if file.take(MAX_SIZE + 1).read_to_string(&mut content)? as u64 > MAX_SIZE {
        return Err(invalid_value());
    }
    Ok(Some(content))
}

pub(super) fn configured_home(backend: Backend, content: &str) -> io::Result<UnitHome> {
    match backend {
        Backend::Launchd => super::launchd::configured_home(content),
        Backend::Systemd => super::systemd::configured_home(content),
    }
}
