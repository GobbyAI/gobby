//! The gterm host as a per-user launchd job on macOS.
//!
//! A host started as a launchd job is its own responsible process, so pane
//! shells and the builds they run are attributed to it instead of to
//! themselves. The job is bootstrapped from a plist written under
//! `<socket_dir>/launchd/`, and the plist is deleted on every exit path. The
//! host's environment is what the plain spawn passes, minus the supervisor
//! descriptor, which names nothing inside a launchd job.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};

use super::HostOptions;

/// Every gterm host job label starts with this prefix. [`job_label`] appends
/// the first 12 hex digits of sha256(resolved socket_dir), so an isolated test
/// daemon or a second GOBBY_HOME never shares, and so never boots out, the
/// production job.
pub const LABEL_PREFIX: &str = "com.gobby.gterm";
pub const LABEL_DIGEST_CHARS: usize = 12;
pub const LAUNCHCTL: &str = "/bin/launchctl";
pub const LAUNCHD_DIR_NAME: &str = "launchd";
/// launchctl answers `list` and `bootstrap` locally; a slower call is a failed
/// call, so the spawn falls back instead of hanging.
pub const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(10);
/// launchctl stderr is never surfaced; an error's detail (an exit status)
/// stays well within this many characters.
pub const STDERR_EXCERPT_CHARS: usize = 200;
/// `launchctl list <label>` exits with this status when the label is not loaded.
pub const NOT_FOUND_EXIT: i32 = 113;

/// Keys the job's environment never inherits from the daemon.
const STRIPPED_ENV: [&str; 3] = ["GOBBY_SUPERVISOR_FD", "GOBBY_PANE_ID", "GOBBY_PANE_REF"];
const POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchctlOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Runs one launchctl argv (argv[0] is [`LAUNCHCTL`]) with no shell. A call
/// that outlives [`LAUNCHCTL_TIMEOUT`] returns `ErrorKind::TimedOut`.
pub trait Launchctl: Send + Sync + std::fmt::Debug {
    fn run(&self, argv: &[OsString]) -> std::io::Result<LaunchctlOutput>;
}

#[derive(Debug, Default)]
pub struct SystemLaunchctl;

impl Launchctl for SystemLaunchctl {
    fn run(&self, argv: &[OsString]) -> std::io::Result<LaunchctlOutput> {
        let Some(args) = argv.get(1..) else {
            return Err(std::io::Error::other("empty launchctl argv"));
        };
        // The program is always the fixed absolute path; argv[0] is not trusted.
        let mut child = Command::new(LAUNCHCTL)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        let deadline = Instant::now() + LAUNCHCTL_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "launchctl timed out",
                ));
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        Ok(LaunchctlOutput {
            status: status.code().unwrap_or(-1),
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        })
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

/// The launchctl runner the daemon uses: macOS only.
pub fn platform_launchctl() -> Option<Arc<dyn Launchctl>> {
    if cfg!(target_os = "macos") {
        Some(Arc::new(SystemLaunchctl))
    } else {
        None
    }
}

/// The launchctl runner for the config value of `terminal_host.launchd_job`:
/// None unless the key is `true`; a non-boolean value is an error.
pub fn launchctl_from_config(
    value: Option<&serde_json::Value>,
) -> anyhow::Result<Option<Arc<dyn Launchctl>>> {
    match value {
        None | Some(serde_json::Value::Bool(false)) => Ok(None),
        Some(serde_json::Value::Bool(true)) => Ok(platform_launchctl()),
        Some(_) => anyhow::bail!("terminal_host.launchd_job must be a boolean"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    ForbiddenCharacter,
    UnsafeDirectory,
    PlistExists,
    PlistUnwritable,
    InvalidLabel,
}

impl Refusal {
    pub fn kind(self) -> &'static str {
        match self {
            Self::ForbiddenCharacter => "forbidden_character",
            Self::UnsafeDirectory => "unsafe_directory",
            Self::PlistExists => "plist_exists",
            Self::PlistUnwritable => "plist_unwritable",
            Self::InvalidLabel => "invalid_label",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LaunchdError {
    /// Refused before anything was written or bootstrapped.
    #[error("{}", .0.kind())]
    Refused(Refusal),
    /// launchd reports a host running under the label: never fall back or boot out.
    #[error("host_running")]
    HostRunning,
    /// A launchctl call before bootstrap failed or timed out.
    #[error("launchctl_failed")]
    LaunchctlFailed,
    /// `launchctl bootstrap` failed; carries its exit status only, since its
    /// stderr may echo the plist's environment or argv.
    #[error("bootstrap_failed: exit {0}")]
    BootstrapFailed(i32),
}

impl LaunchdError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Refused(refusal) => refusal.kind(),
            Self::HostRunning => "host_running",
            Self::LaunchctlFailed => "launchctl_failed",
            Self::BootstrapFailed(_) => "bootstrap_failed",
        }
    }

    /// Every error except a running host takes the plain spawn.
    pub fn falls_back(&self) -> bool {
        !matches!(self, Self::HostRunning)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobState {
    pub loaded: bool,
    pub pid: Option<u32>,
    pub last_exit_status: Option<i32>,
}

/// What the plain spawn would run, as one job. It carries argv and the whole
/// environment, so it deliberately has no `Debug`: it is never formatted.
#[derive(Clone)]
pub struct JobSpec<'a> {
    pub socket_dir: &'a Path,
    pub argv: &'a [OsString],
    pub env: &'a [(OsString, OsString)],
    pub log_path: &'a Path,
    pub cwd: &'a Path,
}

pub fn label_for_resolved(resolved_socket_dir: &str) -> String {
    let digest = Sha256::digest(resolved_socket_dir.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{LABEL_PREFIX}.{}", &hex[..LABEL_DIGEST_CHARS])
}

pub fn job_label(socket_dir: &Path) -> std::io::Result<String> {
    let resolved = std::fs::canonicalize(socket_dir)?;
    let resolved = resolved.to_str().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "socket dir is not UTF-8")
    })?;
    Ok(label_for_resolved(resolved))
}

fn is_job_label(label: &str) -> bool {
    label
        .strip_prefix(LABEL_PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|digest| {
            digest.len() == LABEL_DIGEST_CHARS
                && digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

/// The argv the plain spawn runs for `options`.
pub fn host_argv(options: &HostOptions) -> Vec<OsString> {
    let mut argv = vec![
        options.binary_path.clone().into_os_string(),
        OsString::from("host"),
        OsString::from("--socket-dir"),
        options.socket_dir.clone().into_os_string(),
    ];
    argv.extend(options.spawn_args.iter().map(OsString::from));
    argv
}

/// The plain spawn's environment from `base`, minus the supervisor descriptor.
pub fn host_environment(
    base: impl IntoIterator<Item = (OsString, OsString)>,
    options: &HostOptions,
) -> Vec<(OsString, OsString)> {
    let log = options.socket_dir.join("logs").join("gterm.log");
    let mut set: Vec<(OsString, OsString)> =
        vec![(OsString::from("GTERM_LOG_FILE"), log.into_os_string())];
    if let Some(home) = &options.gobby_home {
        set.push((OsString::from("GOBBY_HOME"), home.clone().into_os_string()));
    }
    let mut environment: Vec<(OsString, OsString)> = base
        .into_iter()
        .filter(|(key, _)| {
            !STRIPPED_ENV.iter().any(|stripped| key == stripped)
                && !set.iter().any(|(set_key, _)| set_key == key)
        })
        .collect();
    environment.extend(set);
    environment
}

/// XML 1.0 text: valid UTF-8 and only characters the spec allows. Rust `char`
/// excludes surrogates, so only the C0 controls and U+FFFE/U+FFFF remain. CR
/// is refused too: a parser normalizes it to LF, which would alter the value.
fn xml_text(value: &OsStr) -> Result<&str, LaunchdError> {
    let text = value
        .to_str()
        .ok_or(LaunchdError::Refused(Refusal::ForbiddenCharacter))?;
    let allowed = |ch: char| {
        matches!(ch, '\t' | '\n') || (ch >= ' ' && !matches!(ch, '\u{FFFE}' | '\u{FFFF}'))
    };
    if text.chars().all(allowed) {
        Ok(text)
    } else {
        Err(LaunchdError::Refused(Refusal::ForbiddenCharacter))
    }
}

fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            ch => escaped.push(ch),
        }
    }
    escaped
}

pub fn plist_xml(label: &str, spec: &JobSpec<'_>) -> Result<Vec<u8>, LaunchdError> {
    // Validate every written string before producing any output (fail closed).
    let label = xml_text(OsStr::new(label))?;
    let cwd = xml_text(spec.cwd.as_os_str())?;
    let log = xml_text(spec.log_path.as_os_str())?;
    let argv = spec
        .argv
        .iter()
        .map(|arg| xml_text(arg))
        .collect::<Result<Vec<_>, _>>()?;
    let env = spec
        .env
        .iter()
        .map(|(key, value)| Ok((xml_text(key)?, xml_text(value)?)))
        .collect::<Result<Vec<_>, LaunchdError>>()?;

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    let string = |xml: &mut String, key: &str, value: &str| {
        xml.push_str(&format!(
            "\t<key>{key}</key>\n\t<string>{}</string>\n",
            escape(value)
        ));
    };
    string(&mut xml, "Label", label);
    xml.push_str("\t<key>ProgramArguments</key>\n\t<array>\n");
    for arg in argv {
        xml.push_str(&format!("\t\t<string>{}</string>\n", escape(arg)));
    }
    xml.push_str("\t</array>\n\t<key>EnvironmentVariables</key>\n\t<dict>\n");
    for (key, value) in env {
        xml.push_str(&format!(
            "\t\t<key>{}</key>\n\t\t<string>{}</string>\n",
            escape(key),
            escape(value)
        ));
    }
    xml.push_str("\t</dict>\n");
    string(&mut xml, "WorkingDirectory", cwd);
    string(&mut xml, "StandardOutPath", log);
    string(&mut xml, "StandardErrorPath", log);
    xml.push_str(
        "\t<key>RunAtLoad</key>\n\t<true/>\n\
         \t<key>KeepAlive</key>\n\t<false/>\n\
         \t<key>ProcessType</key>\n\t<string>Interactive</string>\n\
         \t<key>AbandonProcessGroup</key>\n\t<true/>\n\
         </dict>\n</plist>\n",
    );
    Ok(xml.into_bytes())
}

pub fn prepare_dir(socket_dir: &Path, uid: u32) -> Result<PathBuf, LaunchdError> {
    let dir = socket_dir.join(LAUNCHD_DIR_NAME);
    // Created at its final mode, so there is no window with looser bits.
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(LaunchdError::Refused(Refusal::UnsafeDirectory)),
    }
    // Refuse, never repair: a symlink, a non-directory, a foreign owner or any
    // group/other bit means someone else may control what launchd reads.
    let meta = std::fs::symlink_metadata(&dir)
        .map_err(|_| LaunchdError::Refused(Refusal::UnsafeDirectory))?;
    if !meta.file_type().is_dir()
        || meta.uid() != uid
        || meta.permissions().mode() & 0o7777 != 0o700
    {
        return Err(LaunchdError::Refused(Refusal::UnsafeDirectory));
    }
    Ok(dir)
}

/// The plist's file name: the digest label only, never caller text.
fn plist_name(label: &str) -> Result<String, LaunchdError> {
    if !is_job_label(label) {
        return Err(LaunchdError::Refused(Refusal::InvalidLabel));
    }
    Ok(format!("{label}.plist"))
}

/// The checked launchd directory, opened once without following a symlink.
/// Every create and unlink of the plist goes through this descriptor, so a
/// directory swapped for a symlink after the check is never written through.
struct PlistDir {
    fd: OwnedFd,
    path: PathBuf,
}

impl PlistDir {
    fn open(dir: &Path) -> Result<Self, LaunchdError> {
        let fd = rustix::fs::open(
            dir,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| LaunchdError::Refused(Refusal::UnsafeDirectory))?;
        // The descriptor itself is checked: a directory swapped in after the
        // path check must not receive or lose a plist. Its owner must be us
        // and no group or other bit may be set.
        let stat =
            rustix::fs::fstat(&fd).map_err(|_| LaunchdError::Refused(Refusal::UnsafeDirectory))?;
        if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Directory
            || stat.st_uid != current_uid()
            || u32::from(stat.st_mode) & 0o077 != 0
        {
            return Err(LaunchdError::Refused(Refusal::UnsafeDirectory));
        }
        Ok(Self {
            fd,
            path: dir.to_owned(),
        })
    }

    fn write(&self, label: &str, data: &[u8]) -> Result<PathBuf, LaunchdError> {
        let name = plist_name(label)?;
        let fd = rustix::fs::openat(
            &self.fd,
            name.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|errno| {
            LaunchdError::Refused(if errno == Errno::EXIST {
                Refusal::PlistExists
            } else {
                Refusal::PlistUnwritable
            })
        })?;
        let mut file = std::fs::File::from(fd);
        if file.write_all(data).is_err() {
            drop(file);
            let _ = rustix::fs::unlinkat(&self.fd, name.as_str(), AtFlags::empty());
            return Err(LaunchdError::Refused(Refusal::PlistUnwritable));
        }
        Ok(self.path.join(name))
    }

    /// `unlinkat` removes a symlink itself and never follows it.
    fn sweep(&self, label: &str) -> Result<(), LaunchdError> {
        match rustix::fs::unlinkat(&self.fd, plist_name(label)?.as_str(), AtFlags::empty()) {
            Ok(()) => Ok(()),
            Err(errno) if errno == Errno::NOENT => Ok(()),
            Err(_) => Err(LaunchdError::Refused(Refusal::PlistUnwritable)),
        }
    }
}

pub fn write_plist(dir: &Path, label: &str, data: &[u8]) -> Result<PathBuf, LaunchdError> {
    PlistDir::open(dir)?.write(label, data)
}

/// Remove `<label>.plist` from the checked directory `dir`; a missing file is fine.
pub fn sweep_plist(dir: &Path, label: &str) -> Result<(), LaunchdError> {
    PlistDir::open(dir)?.sweep(label)
}

/// Deletes the written plist on every exit path, unwinding included.
struct PlistGuard<'a> {
    dir: &'a PlistDir,
    label: &'a str,
}

impl Drop for PlistGuard<'_> {
    fn drop(&mut self) {
        let _ = self.dir.sweep(self.label);
    }
}

fn run(launchctl: &dyn Launchctl, argv: &[&OsStr]) -> Result<LaunchctlOutput, LaunchdError> {
    let argv: Vec<OsString> = argv.iter().map(|arg| arg.to_os_string()).collect();
    launchctl
        .run(&argv)
        .map_err(|_| LaunchdError::LaunchctlFailed)
}

/// The text after `"key" = ` on the key's line, leading whitespace skipped;
/// `None` when the key is absent.
fn field<'a>(listing: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("\"{key}\" = ");
    listing
        .lines()
        .find_map(|line| line.trim_start().strip_prefix(&prefix))
}

fn ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// ASCII digits only, inside the u32 range: no sign, no other script's digits.
fn parse_pid(text: &str) -> Option<u32> {
    ascii_digits(text).then(|| text.parse().ok()).flatten()
}

/// An optional '-' then ASCII digits, inside the i32 range.
fn parse_status(text: &str) -> Option<i32> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    ascii_digits(digits).then(|| text.parse().ok()).flatten()
}

/// Absent is `None`; present but unreadable is an error, never "no value".
fn listing_int<T>(
    listing: &str,
    key: &str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>, LaunchdError> {
    match field(listing, key) {
        None => Ok(None),
        Some(value) => value
            .trim()
            .strip_suffix(';')
            .and_then(parse)
            .map(Some)
            .ok_or(LaunchdError::LaunchctlFailed),
    }
}

pub fn job_state(launchctl: &dyn Launchctl, label: &str) -> Result<JobState, LaunchdError> {
    let output = run(
        launchctl,
        &[OsStr::new(LAUNCHCTL), OsStr::new("list"), OsStr::new(label)],
    )?;
    if output.status == NOT_FOUND_EXIT {
        return Ok(JobState {
            loaded: false,
            pid: None,
            last_exit_status: None,
        });
    }
    if output.status != 0 {
        return Err(LaunchdError::LaunchctlFailed);
    }
    // Fail closed: a listing that does not name this label, or whose PID or
    // status is unreadable, is never read as "not loaded" or "no host".
    // The Label line ends at its ';', with no trailing whitespace, as Python reads it.
    let quoted = format!("\"{label}\";");
    if field(&output.stdout, "Label") != Some(quoted.as_str()) {
        return Err(LaunchdError::LaunchctlFailed);
    }
    Ok(JobState {
        loaded: true,
        pid: listing_int(&output.stdout, "PID", parse_pid)?,
        last_exit_status: listing_int(&output.stdout, "LastExitStatus", parse_status)?,
    })
}

fn bootout(launchctl: &dyn Launchctl, uid: u32, label: &str) -> Result<bool, LaunchdError> {
    let target = format!("gui/{uid}/{label}");
    let output = run(
        launchctl,
        &[
            OsStr::new(LAUNCHCTL),
            OsStr::new("bootout"),
            OsStr::new(&target),
        ],
    )?;
    Ok(output.status == 0)
}

/// Bootstrap the host job and return its label.
pub fn launch(
    launchctl: &dyn Launchctl,
    uid: u32,
    spec: &JobSpec<'_>,
) -> Result<String, LaunchdError> {
    let label =
        job_label(spec.socket_dir).map_err(|_| LaunchdError::Refused(Refusal::UnsafeDirectory))?;
    let data = plist_xml(&label, spec)?;
    let dir = PlistDir::open(&prepare_dir(spec.socket_dir, uid)?)?;
    let state = job_state(launchctl, &label)?;
    if state.pid.is_some() {
        return Err(LaunchdError::HostRunning);
    }
    if state.loaded {
        // A loaded label with no process is a finished host; bootstrap refuses
        // a label that is still loaded.
        bootout(launchctl, uid, &label)?;
    }
    // Sweep a plist a crashed launch left behind; only inside the checked dir.
    dir.sweep(&label)?;
    let path = dir.write(&label, &data)?;
    let output = {
        let _guard = PlistGuard {
            dir: &dir,
            label: &label,
        };
        let domain = format!("gui/{uid}");
        run(
            launchctl,
            &[
                OsStr::new(LAUNCHCTL),
                OsStr::new("bootstrap"),
                OsStr::new(&domain),
                path.as_os_str(),
            ],
        )?
    };
    if output.status != 0 {
        return Err(LaunchdError::BootstrapFailed(output.status));
    }
    Ok(label)
}

/// Boot out `label` only when launchd shows no host running under it.
pub fn bootout_exited(
    launchctl: &dyn Launchctl,
    uid: u32,
    label: &str,
) -> Result<bool, LaunchdError> {
    let state = job_state(launchctl, label)?;
    if !state.loaded || state.pid.is_some() {
        return Ok(false);
    }
    bootout(launchctl, uid, label)
}

fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// A label for a warning: a digest, so it names no path. Never the JobSpec.
fn warning_label(socket_dir: &Path) -> String {
    job_label(socket_dir).unwrap_or_else(|_| LABEL_PREFIX.to_owned())
}

/// Start the host as a job for `options`. `Ok(Some(label))` is a bootstrapped
/// job; `Ok(None)` means take the plain spawn (one warning, label and kind
/// only). A host launchd reports running is never bypassed: that is an error.
pub(super) fn spawn_job(
    options: &HostOptions,
    launchctl: &dyn Launchctl,
) -> Result<Option<String>, super::HostFailure> {
    let argv = host_argv(options);
    let env = host_environment(std::env::vars_os(), options);
    let log_path = options.socket_dir.join("logs").join("gterm.log");
    let launched = std::env::current_dir()
        .map_err(|_| LaunchdError::Refused(Refusal::UnsafeDirectory))
        .and_then(|cwd| {
            launch(
                launchctl,
                current_uid(),
                &JobSpec {
                    socket_dir: &options.socket_dir,
                    argv: &argv,
                    env: &env,
                    log_path: &log_path,
                    cwd: &cwd,
                },
            )
        });
    match launched {
        Ok(label) => Ok(Some(label)),
        Err(error) if !error.falls_back() => Err(super::HostFailure::PreAdoptionIo(
            "launchd reports a gterm host running under its job label".into(),
        )),
        Err(error) => {
            eprintln!(
                "gterm host launchd job {} unavailable ({}); using the plain spawn",
                warning_label(&options.socket_dir),
                error.kind()
            );
            Ok(None)
        }
    }
}

/// After an explicit drain, remove launchd's record of the finished job.
pub(super) fn bootout_after_drain(launchctl: &dyn Launchctl, socket_dir: &Path) {
    let Ok(label) = job_label(socket_dir) else {
        return;
    };
    if let Err(error) = bootout_exited(launchctl, current_uid(), &label) {
        eprintln!(
            "gterm host launchd job {label} not booted out ({})",
            error.kind()
        );
    }
}

#[cfg(test)]
mod tests;
