//! The shared fake child driver: a stand-in for a provider CLI that a consumer's tests launch
//! through the launcher in place of the real one (ruling 0cec43b0). Test support only, behind the
//! `fake-child` feature, on macOS and Linux.
//!
//! A consumer adds a test target with `harness = false` whose `main` returns [`main`], and a
//! test links that binary into an owner-only directory of its own under any name, then launches
//! the link both as the provider and as its watchdog host. The link's directory, the directory
//! of `argv[0]` (the working directory when the link is launched by a bare name), holds:
//!
//! - `.fake-child-script`, written by the test; without it the driver exits 0 and writes nothing.
//!   Lines of steps under section headers `launch <n>` (from 1) or `launch *` (every launch
//!   without its own section). A launch with no section exits 0. Steps run in order:
//!   `stdout <text>` and `stderr <text>` write the rest of the line verbatim as one line;
//!   `sleep <ms>`; `reply-json <template>` reads one stdin line as JSON with a nonempty string
//!   `request_id`, replaces the template's quoted `"$request_id"` token (the only placeholder)
//!   with the JSON-escaped ID, and writes the resulting JSON as one line. Missing or malformed
//!   input, an absent placeholder, or invalid reply JSON fails the step (exit 125).
//!   `reply-json-rpc <template>` does the same for a JSON-RPC `id` string.
//!   `expect-stdin-json <JSON>` reads one newline-terminated line and compares its parsed JSON
//!   value with the given value. Invalid input, an early EOF, or a mismatch fails the step.
//!   `exit-after-stdin-byte` waits for an input byte and exits immediately. No input is recorded;
//!   EOF before any byte fails the step. Use with writes larger than a pipe buffer.
//!   `read-stdin` reads and records the remaining standard input to its end.
//!   `write <name> <text>` writes the rest of the line to
//!   `<name>` in the working directory; `size <i>` writes the byte size of the file named by
//!   argument `i` (`argv[0]` is the program); `ignore-term`; `grandchild` leaves a sleeping
//!   grandchild; `hang`; `flood stdout` or `flood stderr` writes without end; `exit <code>`.
//!   One space separates a step from its text. An unknown step (a blank line is one), or a step
//!   that cannot be carried out, ends the launch with exit code 125. A hang, an ignored
//!   TERM, a grandchild and a flood each end by themselves [`LIFETIME`] after the launch
//!   started.
//! - `.fake-child-record.<n>`, launch `n`'s record, read with [`Record::read`]. It is created
//!   owner-only and whole when the launch starts, so it exists while a launch hangs; the launch's
//!   input and working directory names are added when it reaches its exit.
//!
//! The driver never writes its arguments, environment or raw input to a stream; `reply-json`
//! echoes only the declared request ID. [`Record`] has no `Debug`: a test compares recorded
//! values without printing them.

use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

/// How long a hang, an ignored TERM, a grandchild or a flood lasts when no stop comes.
pub const LIFETIME: Duration = Duration::from_secs(60);

const SCRIPT: &str = ".fake-child-script";
const RECORD: &str = ".fake-child-record";
const EXIT: &str = ".fake-child-exit";
const GRANDCHILD: &str = ".fake-child-grandchild";
/// The exit code of a launch the driver could not set up or whose script it cannot play.
const BROKEN: u8 = 125;

/// What one launch of the driver received.
pub struct Record {
    /// Its arguments, `argv[0]` as given.
    pub argv: Vec<OsString>,
    /// Its working directory.
    pub cwd: PathBuf,
    /// Its environment.
    pub env: Vec<(OsString, OsString)>,
    /// Its standard input, when its script read it and it reached its exit.
    pub stdin: Option<Vec<u8>>,
    /// The names in its working directory, when it reached its exit.
    pub cwd_files: Option<Vec<OsString>>,
    /// The grandchild its script left, once started.
    pub grandchild: Option<i32>,
}

impl Record {
    /// The record of launch `launch` (from 1) of the driver linked into `dir`, once it started.
    pub fn read(dir: &Path, launch: usize) -> Option<Self> {
        let start = fs::read(dir.join(format!("{RECORD}.{launch}"))).ok()?;
        let mut items = start.split(|&byte| byte == 0);
        let mut next = || items.next().map(|item| OsStr::from_bytes(item).to_owned());
        let count = |item: Option<OsString>| item?.to_str()?.parse::<usize>().ok();
        let argv = (0..count(next())?).map(|_| next()).collect::<Option<_>>()?;
        let cwd = PathBuf::from(next()?);
        let env = (0..count(next())?)
            .map(|_| Some((next()?, next()?)))
            .collect::<Option<_>>()?;
        let (stdin, cwd_files) = match fs::read(dir.join(format!("{EXIT}.{launch}"))) {
            Ok(exit) => {
                let (stdin, names) = decode_exit(&exit)?;
                (stdin, Some(names))
            }
            Err(_) => (None, None),
        };
        let grandchild = fs::read_to_string(dir.join(format!("{GRANDCHILD}.{launch}")))
            .ok()
            .and_then(|pid| pid.trim().parse().ok());
        Some(Self {
            argv,
            cwd,
            env,
            stdin,
            cwd_files,
            grandchild,
        })
    }
}

/// The driver: the watchdog when launched as one, otherwise one scripted launch.
#[must_use]
pub fn main() -> ExitCode {
    if let Some(code) = super::dispatch_watchdog() {
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    let started = Instant::now();
    let argv: Vec<OsString> = std::env::args_os().collect();
    let home = match argv.first().map(Path::new).and_then(Path::parent) {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    // Where no test put a script (a test runner runs or lists every test target), the driver
    // records nothing: the environment it holds there is the runner's.
    let Ok(script) = fs::read_to_string(home.join(SCRIPT)) else {
        return ExitCode::SUCCESS;
    };
    let Ok(cwd) = std::env::current_dir() else {
        return ExitCode::from(BROKEN);
    };
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let Ok(launch) = claim(&home, &encode_start(&argv, &cwd, &env)) else {
        return ExitCode::from(BROKEN);
    };
    let mut launch_run = Launch {
        home,
        launch,
        argv,
        started,
        stdin: None,
    };
    match launch_run.play(&section(&script, launch)) {
        Some(code) => {
            if launch_run.record_exit().is_err() {
                return ExitCode::from(BROKEN);
            }
            ExitCode::from(code)
        }
        None => ExitCode::from(BROKEN),
    }
}

/// One running launch.
struct Launch {
    home: PathBuf,
    launch: usize,
    argv: Vec<OsString>,
    started: Instant,
    stdin: Option<Vec<u8>>,
}

impl Launch {
    /// Plays `steps`; the exit code, or None for a step it cannot play.
    fn play(&mut self, steps: &[&str]) -> Option<u8> {
        for step in steps {
            let (keyword, text) = step.split_once(' ').unwrap_or((step, ""));
            match keyword {
                "stdout" => line(&mut io::stdout(), text),
                "stderr" => line(&mut io::stderr(), text),
                "sleep" => std::thread::sleep(Duration::from_millis(text.parse().ok()?)),
                "reply-json" | "reply-json-rpc" => {
                    let id_key = if keyword == "reply-json-rpc" {
                        "id"
                    } else {
                        "request_id"
                    };
                    reply_json(
                        &mut io::stdin().lock(),
                        &mut io::stdout().lock(),
                        id_key,
                        text,
                    )?;
                }
                "expect-stdin-json" => {
                    let expected: serde_json::Value = serde_json::from_str(text).ok()?;
                    let mut input = String::new();
                    io::stdin().lock().read_line(&mut input).ok()?;
                    if !input.ends_with('\n') {
                        return None;
                    }
                    let actual: serde_json::Value = serde_json::from_str(&input).ok()?;
                    if actual != expected {
                        return None;
                    }
                }
                "exit-after-stdin-byte" => {
                    io::stdin().lock().read_exact(&mut [0]).ok()?;
                    return Some(0);
                }
                "read-stdin" => {
                    let mut input = Vec::new();
                    io::stdin().read_to_end(&mut input).ok()?;
                    self.stdin = Some(input);
                }
                "write" => {
                    let (name, contents) = text.split_once(' ').unwrap_or((text, ""));
                    fs::write(name, contents).ok()?;
                }
                "size" => {
                    let file = self.argv.get(text.parse::<usize>().ok()?)?;
                    let size = fs::metadata(file).ok()?.len();
                    line(&mut io::stdout(), &size.to_string());
                }
                // SAFETY: only TERM's disposition changes, to the ignore action; no handler runs.
                "ignore-term" => unsafe {
                    libc::signal(libc::SIGTERM, libc::SIG_IGN);
                },
                "grandchild" => self.grandchild()?,
                "hang" => std::thread::sleep(self.remaining()),
                "flood" => self.flood(text)?,
                "exit" => return text.parse().ok(),
                _ => return None,
            }
        }
        Some(0)
    }

    /// What is left of the launch's [`LIFETIME`].
    fn remaining(&self) -> Duration {
        LIFETIME.saturating_sub(self.started.elapsed())
    }

    /// Starts a grandchild that sleeps out the launch's lifetime and records its pid.
    fn grandchild(&self) -> Option<()> {
        let child = Command::new("/bin/sleep")
            .arg(self.remaining().as_secs().max(1).to_string())
            .stdin(Stdio::null())
            .spawn()
            .ok()?;
        let pid = child.id().to_string();
        let path = self.home.join(format!("{GRANDCHILD}.{}", self.launch));
        owner_only(&path)
            .and_then(|mut file| file.write_all(pid.as_bytes()))
            .ok()
    }

    /// Writes pattern bytes to `stream` until a write fails or the lifetime ends.
    fn flood(&self, stream: &str) -> Option<()> {
        let chunk = [b'x'; 1 << 16];
        let write = |bytes: &[u8]| match stream {
            "stdout" => io::stdout().write_all(bytes),
            "stderr" => io::stderr().write_all(bytes),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        };
        write(&[]).ok()?;
        while !self.remaining().is_zero() && write(&chunk).is_ok() {}
        Some(())
    }

    /// Adds the launch's input and working directory names to its record.
    fn record_exit(&self) -> io::Result<()> {
        let mut names: Vec<OsString> = fs::read_dir(".")?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?;
        names.sort();
        let mut exit = Vec::new();
        match &self.stdin {
            Some(input) => {
                exit.extend_from_slice(input.len().to_string().as_bytes());
                exit.push(0);
                exit.extend_from_slice(input);
            }
            None => exit.extend_from_slice(b"-\0"),
        }
        for name in names {
            exit.extend_from_slice(name.as_bytes());
            exit.push(0);
        }
        let staged = self.home.join(format!("{EXIT}.tmp.{}", std::process::id()));
        owner_only(&staged)?.write_all(&exit)?;
        fs::rename(staged, self.home.join(format!("{EXIT}.{}", self.launch)))
    }
}

/// Validates the request and complete reply before writing the single reply line.
fn reply_json(
    input: &mut impl BufRead,
    output: &mut impl Write,
    id_key: &str,
    template: &str,
) -> Option<()> {
    const PLACEHOLDER: &str = "\"$request_id\"";
    let mut request = String::new();
    input.read_line(&mut request).ok()?;
    let request: serde_json::Value = serde_json::from_str(&request).ok()?;
    let id = request.get(id_key)?.as_str().filter(|id| !id.is_empty())?;
    if !template.contains(PLACEHOLDER) {
        return None;
    }
    let encoded_id = serde_json::to_string(id).ok()?;
    let mut reply = template.replace(PLACEHOLDER, &encoded_id);
    serde_json::from_str::<serde_json::Value>(&reply).ok()?;
    reply.push('\n');
    output.write_all(reply.as_bytes()).ok()?;
    output.flush().ok()
}

/// Writes `text` and a newline to `stream` and flushes it; a closed stream is the reader's choice.
fn line(stream: &mut impl Write, text: &str) {
    let _ = writeln!(stream, "{text}").and_then(|()| stream.flush());
}

/// The steps of the section for `launch`, else those of `launch *`.
fn section(script: &str, launch: usize) -> Vec<&str> {
    let own = format!("launch {launch}");
    let mut chosen: Option<Vec<&str>> = None;
    let mut fallback = Vec::new();
    let mut current: Option<&str> = None;
    for line in script.lines() {
        if line.starts_with("launch ") {
            current = Some(line);
            if line == own {
                chosen = Some(Vec::new());
            }
            continue;
        }
        match current {
            Some(header) if header == own => chosen.get_or_insert_with(Vec::new).push(line),
            Some("launch *") => fallback.push(line),
            _ => {}
        }
    }
    chosen.unwrap_or(fallback)
}

/// The record's start: the argument count and arguments, the working directory, and the
/// variable count and pairs, each item NUL-terminated (none can hold a NUL).
fn encode_start(argv: &[OsString], cwd: &Path, env: &[(OsString, OsString)]) -> Vec<u8> {
    let mut items: Vec<&[u8]> = Vec::new();
    let argc = argv.len().to_string();
    let envc = env.len().to_string();
    items.push(argc.as_bytes());
    items.extend(argv.iter().map(|arg| arg.as_bytes()));
    items.push(cwd.as_os_str().as_bytes());
    items.push(envc.as_bytes());
    for (key, value) in env {
        items.push(key.as_bytes());
        items.push(value.as_bytes());
    }
    let mut start = Vec::new();
    for item in items {
        start.extend_from_slice(item);
        start.push(0);
    }
    start
}

/// The input (`-` when unread, else its length then its bytes) and the NUL-terminated names.
fn decode_exit(exit: &[u8]) -> Option<(Option<Vec<u8>>, Vec<OsString>)> {
    let header = exit.iter().position(|&byte| byte == 0)?;
    let (stdin, rest) = match &exit[..header] {
        b"-" => (None, &exit[header + 1..]),
        length => {
            let length: usize = std::str::from_utf8(length).ok()?.parse().ok()?;
            let body = exit.get(header + 1..header + 1 + length)?;
            (Some(body.to_vec()), &exit[header + 1 + length..])
        }
    };
    let names = rest
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| OsString::from_vec(name.to_vec()))
        .collect();
    Some((stdin, names))
}

/// Claims the next launch number: the record is staged owner-only and whole, then linked to the
/// first free `.fake-child-record.<n>`, so concurrent launches never share a number or see a
/// partial record.
fn claim(home: &Path, start: &[u8]) -> io::Result<usize> {
    let staged = home.join(format!("{RECORD}.tmp.{}", std::process::id()));
    owner_only(&staged)?.write_all(start)?;
    let mut launch = 1;
    let claimed = loop {
        match fs::hard_link(&staged, home.join(format!("{RECORD}.{launch}"))) {
            Ok(()) => break Ok(launch),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => launch += 1,
            Err(error) => break Err(error),
        }
    };
    let _ = fs::remove_file(&staged);
    claimed
}

/// A new file only its owner can read or write.
fn owner_only(path: &Path) -> io::Result<fs::File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::reply_json;

    #[test]
    fn reply_json_rejects_invalid_requests_and_templates_without_writing() {
        const TEMPLATE: &str = r#"{"request_id":"$request_id","payload":"fixture"}"#;
        for (request, template) in [
            ("", TEMPLATE),
            ("not JSON\n", TEMPLATE),
            ("{}\n", TEMPLATE),
            ("{\"request_id\":null}\n", TEMPLATE),
            ("{\"request_id\":\"\"}\n", TEMPLATE),
            ("{\"request_id\":\"fixture\"}\n", "{}"),
            ("{\"request_id\":\"fixture\"}\n", "\"$request_id\" invalid"),
        ] {
            let mut input = request.as_bytes();
            let mut output = Vec::new();
            assert!(reply_json(&mut input, &mut output, "request_id", template).is_none());
            assert!(output.is_empty());
        }
    }
}
