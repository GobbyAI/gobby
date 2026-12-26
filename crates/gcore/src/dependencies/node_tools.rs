use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::LazyLock;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;

use super::{DependencyOptions, DependencyState, DependencyStatus, is_executable};
use crate::version_pins::IMPECCABLE_NODE_MIN_VERSION;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_DELAY: Duration = Duration::from_millis(500);

struct Tool {
    key: &'static str,
    name: &'static str,
    executable: &'static str,
    args: &'static [&'static str],
    minimum: Option<&'static str>,
    action: &'static str,
}

const NODE: Tool = Tool {
    key: "node",
    name: "Node.js",
    executable: "node",
    args: &["--version"],
    minimum: Some(IMPECCABLE_NODE_MIN_VERSION),
    action: "Install Node.js 22.12.0 or newer and retry.",
};

pub(super) fn git(options: &DependencyOptions) -> DependencyStatus {
    Tool {
        key: "git",
        name: "Git",
        executable: "git",
        args: &["--version"],
        minimum: Some("2.38.0"),
        action: "Install Git 2.38.0 or newer and retry.",
    }
    .status(options)
}

pub(super) fn node(options: &DependencyOptions) -> DependencyStatus {
    #[cfg(unix)]
    if let Some(path) = find(options, NODE.executable) {
        return cached_node(options, path);
    }
    NODE.status(options)
}

pub(super) fn docker(options: &DependencyOptions) -> DependencyStatus {
    Tool {
        key: "docker",
        name: "Docker Engine",
        executable: "docker",
        args: &["--version"],
        minimum: None,
        action: "Install Docker Engine and retry.",
    }
    .status(options)
}

pub(super) fn docker_compose(options: &DependencyOptions) -> DependencyStatus {
    Tool {
        key: "docker_compose",
        name: "Docker Compose",
        executable: "docker",
        args: &["compose", "version", "--short"],
        minimum: options.managed_services.then_some("2.7.0"),
        action: "Install Docker Compose 2.7.0 or newer and retry.",
    }
    .status(options)
}

pub(super) fn tailscale(options: &DependencyOptions) -> DependencyStatus {
    Tool {
        key: "tailscale",
        name: "Tailscale",
        executable: "tailscale",
        args: &["version"],
        minimum: None,
        action: "Reinstall Tailscale to restore version reporting.",
    }
    .status(options)
}

pub(super) fn docker_running(options: &DependencyOptions) -> DependencyStatus {
    let Some(path) = find(options, "docker") else {
        return DependencyStatus::default();
    };
    match run(options, &path, &["info"], PROBE_TIMEOUT, false) {
        Ok(output) if output.status.success() => DependencyStatus {
            state: DependencyState::Healthy,
            ..DependencyStatus::default()
        },
        Err(RunError::Deadline) => DependencyStatus::timed_out("docker_running"),
        _ => DependencyStatus::default(),
    }
}

pub(super) fn find(options: &DependencyOptions, executable: &str) -> Option<PathBuf> {
    if options.search_path.is_empty() {
        return None;
    }
    let executable = if cfg!(windows) && executable != "ocr" {
        format!("{executable}.exe")
    } else {
        executable.to_owned()
    };
    std::env::split_paths(&options.search_path)
        .map(|directory| directory.join(&executable))
        .find(|path| is_executable(path))
        .and_then(|path| path.canonicalize().ok())
}

impl Tool {
    fn status(&self, options: &DependencyOptions) -> DependencyStatus {
        match find(options, self.executable) {
            Some(path) => self.installed(options, path),
            None => self.missing(),
        }
    }

    fn requirement(&self) -> String {
        self.minimum.map_or_else(
            || "a verifiable version".to_owned(),
            |minimum| format!(">={minimum}"),
        )
    }

    fn missing(&self) -> DependencyStatus {
        DependencyStatus {
            state: DependencyState::Missing,
            minimum_version: self.minimum.map(str::to_owned),
            error: Some(format!(
                "{} is missing; detected version unavailable, requires {}. {}",
                self.name,
                self.requirement(),
                self.action
            )),
            ..DependencyStatus::default()
        }
    }

    fn installed(&self, options: &DependencyOptions, path: PathBuf) -> DependencyStatus {
        let mut outcome = attempt(options, &path, self.args);
        if matches!(&outcome, Err(ProbeFailure::Failed(_))) {
            let retry = options.deadline.map_or(RETRY_DELAY, |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(RETRY_DELAY)
            });
            thread::sleep(retry);
            outcome = attempt(options, &path, self.args);
        }
        let error = match outcome {
            Ok(output) => return self.classify(path, &output),
            Err(ProbeFailure::Deadline) => return DependencyStatus::timed_out(self.key),
            #[cfg(unix)]
            Err(ProbeFailure::Timeout) => format!(
                "{} version check timed out after 10s at {}; the machine may be overloaded. Retry when load drops.",
                self.name,
                path.display()
            ),
            Err(ProbeFailure::Failed(reason)) => format!(
                "{} version check failed at {} ({reason}); requires {}. A loaded machine can cause this; retry when load drops. {}",
                self.name,
                path.display(),
                self.requirement(),
                self.action
            ),
        };
        DependencyStatus {
            minimum_version: self.minimum.map(str::to_owned),
            path: Some(path),
            error: Some(error),
            ..DependencyStatus::default()
        }
    }

    fn classify(&self, path: PathBuf, output: &str) -> DependencyStatus {
        let (state, installed_version, error) = match version(output) {
            Some((display, numeric)) => {
                if self
                    .minimum
                    .and_then(version)
                    .is_some_and(|(_, minimum)| numeric < minimum)
                {
                    (
                        DependencyState::Outdated,
                        Some(display.to_owned()),
                        Some(format!(
                            "{} is outdated; detected {display}, requires {}. {}",
                            self.name,
                            self.requirement(),
                            self.action
                        )),
                    )
                } else {
                    (DependencyState::Healthy, Some(display.to_owned()), None)
                }
            }
            None => {
                let raw = output.trim();
                let installed = (!raw.is_empty()).then(|| raw.to_owned());
                let detected = installed
                    .as_deref()
                    .map_or_else(|| "unavailable".to_owned(), python_repr);
                (
                    DependencyState::Invalid,
                    installed,
                    Some(format!(
                        "{} version is invalid; detected {detected}, requires {}. {}",
                        self.name,
                        self.requirement(),
                        self.action
                    )),
                )
            }
        };
        DependencyStatus {
            state,
            installed_version,
            minimum_version: self.minimum.map(str::to_owned),
            path: Some(path),
            error,
            ..DependencyStatus::default()
        }
    }
}

fn version(output: &str) -> Option<(&str, [u64; 4])> {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?:^|[^A-Za-z0-9])v?(([0-9]+(?:\.[0-9]+){1,3})(?:[-+]?[A-Za-z][A-Za-z0-9.-]*)?)",
        )
        .expect("fixed version expression")
    });
    let captures = VERSION.captures(output.trim())?;
    let mut numeric = [0; 4];
    for (slot, part) in numeric.iter_mut().zip(captures.get(2)?.as_str().split('.')) {
        *slot = part.parse().ok()?;
    }
    Some((captures.get(1)?.as_str(), numeric))
}

fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::from(quote);
    for c in text.chars() {
        match c {
            c if c == quote => {
                output.push('\\');
                output.push(c);
            }
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            c if c.is_ascii_control() => output.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => output.push(c),
        }
    }
    output.push(quote);
    output
}

#[cfg(unix)]
fn cached_node(options: &DependencyOptions, path: PathBuf) -> DependencyStatus {
    use std::os::unix::fs::MetadataExt as _;
    use std::sync::Mutex;

    #[derive(Clone, Eq, PartialEq)]
    struct Identity {
        device: u64,
        inode: u64,
        size: u64,
        modified: (i64, i64),
        changed: (i64, i64),
    }
    fn identity(path: &Path) -> Option<Identity> {
        let metadata = path.metadata().ok()?;
        Some(Identity {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    static HEALTHY: Mutex<Option<(Identity, DependencyStatus)>> = Mutex::new(None);
    let Some(before) = identity(&path) else {
        return NODE.installed(options, path);
    };
    if let Some(status) = HEALTHY.lock().ok().and_then(|cache| {
        let (cached, row) = cache.as_ref()?;
        (*cached == before && row.path.as_deref() == Some(path.as_path())).then(|| row.clone())
    }) {
        return status;
    }
    // A fresh executable can spend tens of seconds in the OS's first-exec checks.
    let _ = run(options, &path, NODE.args, Duration::from_secs(120), false);
    let status = NODE.installed(options, path);
    if status.state == DependencyState::Healthy
        && status.path.as_deref().and_then(identity).as_ref() == Some(&before)
        && let Ok(mut cache) = HEALTHY.lock()
    {
        *cache = Some((before, status.clone()));
    }
    status
}

enum ProbeFailure {
    Failed(String),
    #[cfg(unix)]
    Timeout,
    Deadline,
}

fn attempt(
    options: &DependencyOptions,
    path: &Path,
    args: &[&str],
) -> Result<String, ProbeFailure> {
    let output = run(options, path, args, PROBE_TIMEOUT, true).map_err(|error| match error {
        RunError::Deadline => ProbeFailure::Deadline,
        #[cfg(unix)]
        RunError::Timeout => ProbeFailure::Timeout,
        RunError::Io(error) => ProbeFailure::Failed(format!("could not run: {error}")),
    })?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let mut message = format!("exit {}", output.status.code().unwrap_or(-1));
        let details: String = stderr
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(200)
            .collect();
        if !details.is_empty() {
            message.push_str(": ");
            message.push_str(&details);
        }
        return Err(ProbeFailure::Failed(message));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(if stdout.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    }
    .to_owned())
}

enum RunError {
    Io(io::Error),
    #[cfg(unix)]
    Timeout,
    Deadline,
}

impl From<io::Error> for RunError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[cfg(unix)]
fn run(
    options: &DependencyOptions,
    path: &Path,
    args: &[&str],
    timeout: Duration,
    capture: bool,
) -> Result<Output, RunError> {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    let start = Instant::now();
    let probe_deadline = start + timeout;
    let report_first = options
        .deadline
        .is_some_and(|deadline| deadline <= probe_deadline);
    let deadline = options
        .deadline
        .map_or(probe_deadline, |deadline| deadline.min(probe_deadline));
    let timeout_error = || {
        if report_first {
            RunError::Deadline
        } else {
            RunError::Timeout
        }
    };
    if start >= deadline {
        return Err(timeout_error());
    }

    let stream = || {
        if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    };
    let mut child = Command::new(path)
        .args(args)
        .env("PATH", &options.search_path)
        .stdin(Stdio::null())
        .stdout(stream())
        .stderr(stream())
        .process_group(0)
        .spawn()?;
    let result = (|| {
        let mut stdout = child.stdout.take().map(Pipe::new).transpose()?;
        let mut stderr = child.stderr.take().map(Pipe::new).transpose()?;
        loop {
            if let Some(stdout) = &mut stdout {
                stdout.poll()?;
            }
            if let Some(stderr) = &mut stderr {
                stderr.poll()?;
            }
            if stdout.as_ref().is_none_or(|pipe| pipe.eof)
                && stderr.as_ref().is_none_or(|pipe| pipe.eof)
                && let Some(status) = child.try_wait()?
            {
                return Ok(Output {
                    status,
                    stdout: stdout.map_or_else(Vec::new, |pipe| pipe.bytes),
                    stderr: stderr.map_or_else(Vec::new, |pipe| pipe.bytes),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timeout_error());
            }
            thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    })();
    if result.is_err() {
        if let Ok(group) = i32::try_from(child.id()) {
            // SAFETY: This unreaped child owns the new process group set above.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[cfg(not(unix))]
fn run(
    options: &DependencyOptions,
    _path: &Path,
    _args: &[&str],
    _timeout: Duration,
    _capture: bool,
) -> Result<Output, RunError> {
    if options
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return Err(RunError::Deadline);
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "native dependency probes require Unix",
    )
    .into())
}

#[cfg(unix)]
struct Pipe<R> {
    reader: R,
    bytes: Vec<u8>,
    eof: bool,
}

#[cfg(unix)]
impl<R: io::Read + std::os::fd::AsRawFd> Pipe<R> {
    fn new(reader: R) -> io::Result<Self> {
        let fd = reader.as_raw_fd();
        // SAFETY: The descriptor belongs to this pipe and remains open throughout.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            reader,
            bytes: Vec::new(),
            eof: false,
        })
    }

    fn poll(&mut self) -> io::Result<()> {
        if self.eof {
            return Ok(());
        }
        let mut buffer = [0; 4096];
        match self.reader.read(&mut buffer) {
            Ok(0) => self.eof = true,
            Ok(count) => {
                if self.bytes.len() + count > 65_536 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "version output exceeds 64 KiB",
                    ));
                }
                self.bytes.extend_from_slice(&buffer[..count]);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }
}
