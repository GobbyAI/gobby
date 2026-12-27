//! The terminal a comms verb that writes prompts on, read the way Click reads it.
//!
//! Prompts block the calling thread. Every verb asks all its questions before it sends a
//! request, so no request is in flight while one waits.

#[cfg(unix)]
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, IsTerminal, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, RawFd};

use super::super::operator::{escape_terminal_text, OperatorOutput};

/// Why a prompt got no answer.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    /// Input ended, or the user interrupted: Click's `Aborted!`.
    Aborted,
    /// A terminal whose echo could not be turned off, so a hidden answer was never read.
    #[cfg(unix)]
    EchoStuck,
    /// Hidden terminal input is unavailable on Windows.
    #[cfg(windows)]
    HiddenInputUnavailable,
}

impl From<Stop> for OperatorOutput {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Aborted => Self {
                exit: 1,
                stderr: "Aborted!\n".into(),
                ..Self::default()
            },
            #[cfg(unix)]
            Stop::EchoStuck => Self {
                exit: 1,
                stdout: "Error: Cannot turn off terminal echo.\n".into(),
                ..Self::default()
            },
            #[cfg(windows)]
            Stop::HiddenInputUnavailable => Self {
                exit: 1,
                stderr: "Hidden terminal input is unavailable on Windows.\n".into(),
                ..Self::default()
            },
        }
    }
}

enum Input {
    /// A pipe or a file: answers are read a line at a time, as they are.
    Lines(Box<dyn BufRead + Send>),
    /// A terminal. Hidden answers are read a byte at a time with echo off.
    #[cfg(unix)]
    Terminal(File),
    /// The Windows console supports ordinary input only.
    #[cfg(windows)]
    Terminal(Box<dyn BufRead + Send>),
}

/// Where prompts read their answers, and where the text before each prompt is shown.
pub struct Console {
    input: Input,
    /// `None` writes straight to standard output; a buffer keeps the text for `shown`.
    shown: Option<String>,
}

impl Console {
    /// The process's standard input and output.
    ///
    /// # Errors
    ///
    /// Fails when standard input is a terminal that cannot be opened again for reading.
    pub fn stdin() -> io::Result<Self> {
        let stdin = io::stdin();
        let input = if stdin.is_terminal() {
            #[cfg(unix)]
            {
                Input::Terminal(File::from(stdin.as_fd().try_clone_to_owned()?))
            }
            #[cfg(windows)]
            {
                Input::Terminal(Box::new(BufReader::new(stdin)))
            }
        } else {
            Input::Lines(Box::new(BufReader::new(stdin)))
        };
        Ok(Self { input, shown: None })
    }

    /// Answers read from `input`, as if piped: never a terminal.
    #[must_use]
    pub fn scripted(input: &str) -> Self {
        Self {
            input: Input::Lines(Box::new(Cursor::new(input.as_bytes().to_vec()))),
            shown: Some(String::new()),
        }
    }

    /// Answers read from a terminal, with the shown text kept: the terminal tests' console.
    #[cfg(all(test, unix))]
    pub(super) fn terminal(file: File) -> Self {
        Self {
            input: Input::Terminal(file),
            shown: Some(String::new()),
        }
    }

    #[cfg(all(test, windows))]
    pub(super) fn terminal(reader: impl BufRead + Send + 'static) -> Self {
        Self {
            input: Input::Terminal(Box::new(reader)),
            shown: Some(String::new()),
        }
    }

    /// The text kept so far: everything printed before or by a prompt. Empty when the text
    /// went straight to standard output.
    #[must_use]
    pub fn shown(&self) -> &str {
        self.shown.as_deref().unwrap_or_default()
    }

    pub(super) fn show(&mut self, text: &str) {
        match &mut self.shown {
            Some(kept) => kept.push_str(text),
            None => {
                let mut stdout = io::stdout().lock();
                // A closed standard output loses the text and nothing else, as with print.
                let _ = stdout.write_all(text.as_bytes());
                let _ = stdout.flush();
            }
        }
    }

    /// Click's `prompt`: an empty answer takes `default`, or asks again when there is none.
    pub(super) fn text(&mut self, label: &str, default: Option<&str>) -> Result<String, Stop> {
        let prompt = match default {
            Some(default) => format!("{label} [{}]: ", escape_terminal_text(default)),
            None => format!("{label}: "),
        };
        loop {
            self.show(&prompt);
            let answer = self.line()?.ok_or(Stop::Aborted)?;
            if !answer.is_empty() {
                return Ok(answer);
            }
            if let Some(default) = default {
                return Ok(default.to_owned());
            }
        }
    }

    /// Click's `prompt` with `hide_input`. On a terminal, echo is off before the prompt shows.
    /// A newline follows every answer, and an empty answer asks again.
    pub(super) fn hidden(&mut self, label: &str) -> Result<String, Stop> {
        let prompt = format!("{label}: ");
        loop {
            let answer = match &mut self.input {
                Input::Lines(_) => {
                    self.show(&prompt);
                    self.line()
                }
                #[cfg(unix)]
                Input::Terminal(file) => {
                    let quiet = Quiet::new(file.try_clone().map_err(|_| Stop::EchoStuck)?)?;
                    self.show(&prompt);
                    quiet.read()
                }
                #[cfg(windows)]
                Input::Terminal(_) => return Err(Stop::HiddenInputUnavailable),
            };
            self.show("\n");
            let answer = answer?.ok_or(Stop::Aborted)?;
            if !answer.is_empty() {
                return Ok(answer);
            }
        }
    }

    /// Click's `prompt` with `type=int`.
    pub(super) fn integer(&mut self, label: &str) -> Result<i64, Stop> {
        loop {
            let answer = self.text(label, None)?;
            match answer.trim().parse() {
                Ok(number) => return Ok(number),
                Err(_) => self.show(&format!(
                    "Error: '{}' is not a valid integer.\n",
                    escape_terminal_text(&answer)
                )),
            }
        }
    }

    /// Click's `confirm` with the default no.
    pub(in crate::command) fn confirm(&mut self, question: &str) -> Result<bool, Stop> {
        loop {
            self.show(&format!("{question} [y/N]: "));
            let answer = self.line()?.ok_or(Stop::Aborted)?;
            match answer.trim().to_lowercase().as_str() {
                "y" | "yes" => return Ok(true),
                "n" | "no" | "" => return Ok(false),
                _ => self.show("Error: invalid input\n"),
            }
        }
    }

    /// The rest of the input, read as Python reads text: `\r\n` and `\r` become `\n`. At most
    /// `limit` bytes are read; `Ok(None)` when more remain.
    ///
    /// # Errors
    ///
    /// Fails when the input cannot be read or is not UTF-8.
    pub(super) fn rest(&mut self, limit: usize) -> io::Result<Option<String>> {
        let reader: &mut dyn Read = match &mut self.input {
            Input::Lines(reader) => reader,
            Input::Terminal(file) => file,
        };
        let mut bytes = Vec::new();
        let bound = u64::try_from(limit).map_or(u64::MAX, |limit| limit.saturating_add(1));
        reader.take(bound).read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Ok(None);
        }
        let text = String::from_utf8(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(Some(text.replace("\r\n", "\n").replace('\r', "\n")))
    }

    /// One line without its line ending, or `None` at the end of input.
    fn line(&mut self) -> Result<Option<String>, Stop> {
        let mut bytes = Vec::new();
        match &mut self.input {
            Input::Lines(reader) => {
                if reader
                    .read_until(b'\n', &mut bytes)
                    .map_err(|_| Stop::Aborted)?
                    == 0
                {
                    return Ok(None);
                }
            }
            #[cfg(windows)]
            Input::Terminal(reader) => {
                if reader
                    .read_until(b'\n', &mut bytes)
                    .map_err(|_| Stop::Aborted)?
                    == 0
                {
                    return Ok(None);
                }
            }
            // The terminal's line discipline edits the line, and a read returns at most one.
            #[cfg(unix)]
            Input::Terminal(file) => loop {
                let mut byte = [0];
                match file.read(&mut byte) {
                    Ok(0) if bytes.is_empty() => return Ok(None),
                    Ok(0) => break,
                    Ok(_) => {
                        bytes.push(byte[0]);
                        if byte[0] == b'\n' {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return Err(Stop::Aborted),
                }
            },
        }
        if bytes.ends_with(b"\n") {
            bytes.pop();
            if bytes.ends_with(b"\r") {
                bytes.pop();
            }
        }
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| Stop::Aborted)
    }
}

/// A terminal with echo, line editing and signal keys off. Dropping it restores the saved
/// settings, so every return path of a hidden read gives the terminal back as it was.
#[cfg(unix)]
struct Quiet {
    file: File,
    saved: libc::termios,
}

#[cfg(unix)]
impl Quiet {
    /// Turn echo off, or refuse before anything is read when it stays on.
    fn new(file: File) -> Result<Self, Stop> {
        let fd = file.as_raw_fd();
        let saved = settings(fd).ok_or(Stop::EchoStuck)?;
        let quiet = Self { file, saved };
        // With ISIG off, the interrupt, quit and suspend keys arrive as bytes, so no signal
        // from the keyboard can end the process while echo is off.
        const OFF: libc::tcflag_t = libc::ECHO | libc::ICANON | libc::ISIG;
        let mut changed = saved;
        changed.c_lflag &= !OFF;
        changed.c_cc[libc::VMIN] = 1;
        changed.c_cc[libc::VTIME] = 0;
        // SAFETY: `fd` is open for the call, and `changed` is a complete termios value.
        let set = unsafe { libc::tcsetattr(fd, libc::TCSAFLUSH, &raw const changed) };
        // tcsetattr succeeds when any change applies, so every change is read back.
        let applied = settings(fd).is_some_and(|now| {
            now.c_lflag & OFF == 0 && now.c_cc[libc::VMIN] == 1 && now.c_cc[libc::VTIME] == 0
        });
        if set != 0 || !applied {
            return Err(Stop::EchoStuck);
        }
        Ok(quiet)
    }

    /// Read one hidden answer with the terminal's own keys: its interrupt and quit keys abort,
    /// its end-of-file key ends an empty answer, and its erase and kill keys edit the answer.
    fn read(mut self) -> Result<Option<String>, Stop> {
        let keys = self.saved.c_cc;
        let mut answer = Vec::new();
        loop {
            let mut byte = [0];
            match self.file.read(&mut byte) {
                Ok(0) => return Ok(None),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(Stop::Aborted),
            }
            let byte = byte[0];
            if byte == b'\n' || byte == b'\r' {
                break;
            } else if byte == keys[libc::VINTR] || byte == keys[libc::VQUIT] {
                return Err(Stop::Aborted);
            } else if byte == keys[libc::VEOF] {
                if answer.is_empty() {
                    return Ok(None);
                }
            } else if byte == keys[libc::VERASE] {
                // Drop one character: its continuation bytes, then its first byte.
                while answer.pop().is_some_and(|last| last & 0xC0 == 0x80) {}
            } else if byte == keys[libc::VKILL] {
                answer.clear();
            } else if byte != keys[libc::VSUSP] {
                answer.push(byte);
            }
        }
        String::from_utf8(answer)
            .map(Some)
            .map_err(|_| Stop::Aborted)
    }
}

#[cfg(unix)]
impl Drop for Quiet {
    fn drop(&mut self) {
        // SAFETY: the descriptor is still open, and `saved` came from tcgetattr on it.
        unsafe {
            libc::tcsetattr(
                self.file.as_raw_fd(),
                libc::TCSAFLUSH,
                &raw const self.saved,
            )
        };
    }
}

/// The terminal's settings, or `None` when it has none.
#[cfg(unix)]
fn settings(fd: RawFd) -> Option<libc::termios> {
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `fd` is open for the call, and tcgetattr fills the value when it succeeds.
    if unsafe { libc::tcgetattr(fd, settings.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: tcgetattr returned 0, so it initialized the value.
    Some(unsafe { settings.assume_init() })
}
