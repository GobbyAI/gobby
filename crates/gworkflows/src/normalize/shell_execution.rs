//! Path-invoked programs and the script-body read gate
//! (`shell_execution.py:79-124,162-209` and `_normalization_canonical.py:139,921-930`).

use std::path::{Path, PathBuf};

use super::commands::shell_command_name;
use super::cwd::SHELL_WRAPPER_DEPTH;
use super::execution::{SCRIPT_READ_BUDGET, SHELLS, ShellExecution, read_script_body};
use super::pyre::py_isspace;
use super::words::{UnwrapOptions, unwrap};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};

/// Bytes read to tell a shell script from a native executable (`_HEADER_LIMIT`).
pub(crate) const HEADER_LIMIT: usize = 512;

const ENV_FLAGS: [&str; 7] = [
    "-",
    "-i",
    "-S",
    "-0",
    "-v",
    "--ignore-environment",
    "--debug",
];

const NATIVE_EXECUTABLE_MAGIC: [[u8; 4]; 9] = [
    *b"\x7fELF",
    [0xfe, 0xed, 0xfa, 0xce],
    [0xce, 0xfa, 0xed, 0xfe],
    [0xfe, 0xed, 0xfa, 0xcf],
    [0xcf, 0xfa, 0xed, 0xfe],
    [0xca, 0xfe, 0xba, 0xbe],
    [0xbe, 0xba, 0xfe, 0xca],
    [0xca, 0xfe, 0xba, 0xbf],
    [0xbf, 0xba, 0xfe, 0xca],
];

/// Classify a path-invoked program by its header; fail closed when unsure.
///
/// `None` is a native executable or a script for a non-shell interpreter, which runs like
/// `python script.py`. A shell script (a shell `#!` line, or text a shell runs once execve
/// reports ENOEXEC) names its resolved file in `script_word`. `base` resolves a relative
/// command word, and is `None` once the command may have changed directory.
pub(crate) fn path_execution<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    words: &[String],
    base: Option<&Path>,
    startup_unproven: bool,
) -> Result<Option<ShellExecution>, CheckoutReadError> {
    let words = unwrap(words, UnwrapOptions::default()).words;
    let Some(first) = words.first().filter(|word| word.contains('/')) else {
        return Ok(None);
    };
    let opaque = ShellExecution {
        script_file: true,
        ..ShellExecution::default()
    };
    let Some((path, header)) = reads.read_prefix(first, base, HEADER_LIMIT)? else {
        return Ok(Some(opaque));
    };
    let first_line = header
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default();
    if header
        .get(..4)
        .is_some_and(|magic| NATIVE_EXECUTABLE_MAGIC.iter().any(|known| known == magic))
        && first_line.contains(&0)
    {
        return Ok(None);
    }
    // The read stops at HEADER_LIMIT bytes and cannot tell a full read from the end of the
    // file, so a first line with no newline inside it may be cut: judge it opaque.
    if header.len() == HEADER_LIMIT && !header.contains(&b'\n') {
        return Ok(Some(opaque));
    }
    let mut interpreter = None;
    if let Some(line) = first_line.strip_prefix(b"#!") {
        let Some(name) = shebang_interpreter(line) else {
            return Ok(Some(opaque));
        };
        if !SHELLS.contains(&name.as_str()) {
            return Ok(None);
        }
        interpreter = Some(name);
    }
    let lastpipe = first_line.windows(8).any(|window| window == b"lastpipe");
    Ok(Some(ShellExecution {
        script_file: true,
        script_word: Some(path.to_string_lossy().into_owned()),
        pipeline_subshell: matches!(interpreter.as_deref(), Some("bash" | "sh"))
            && !lastpipe
            && !startup_unproven,
        ..ShellExecution::default()
    }))
}

/// Name the program a `#!` line runs, looking through `env`; `None` when unsure.
fn shebang_interpreter(line: &[u8]) -> Option<String> {
    let line = std::str::from_utf8(line).ok()?;
    let mut words: Vec<&str> = line
        .split(py_isspace)
        .filter(|word| !word.is_empty())
        .collect();
    if words
        .first()
        .is_some_and(|word| shell_command_name(word) == "env")
    {
        words.remove(0);
        while words.first().is_some_and(|word| {
            ENV_FLAGS.contains(word) || (word.contains('=') && !word.starts_with('-'))
        }) {
            words.remove(0);
        }
    }
    let first = words.first().filter(|word| !word.starts_with('-'))?;
    Some(shell_command_name(first).to_owned())
}

/// What a shell invocation runs, once its script file (if any) has been read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ShellProgram {
    /// A script that could not be read, or a program past the wrapper depth: it may do anything.
    Opaque,
    /// A program text, classified like a `-c` program run in the caller's directory.
    Text {
        command: String,
        /// The script file the text was read from.
        script: Option<PathBuf>,
    },
    /// No program text: an interactive shell or one reading stdin.
    Absent,
}

/// The script-body reads one top-level shell command may make (`_script_reads_left`).
///
/// A top-level command grants the budget; nested programs share it.
#[derive(Debug, Clone)]
pub(crate) struct ScriptReads {
    left: usize,
}

impl Default for ScriptReads {
    fn default() -> Self {
        Self {
            left: SCRIPT_READ_BUDGET,
        }
    }
}

impl ScriptReads {
    /// The program `execution` runs at wrapper `depth`, reading its script body while the
    /// budget lasts.
    pub(crate) fn program<B: NodeCheckoutBackend>(
        &mut self,
        reads: &mut CheckoutReads<'_, B>,
        execution: &ShellExecution,
        depth: usize,
        base: Option<&Path>,
    ) -> Result<ShellProgram, CheckoutReadError> {
        let mut command = execution.command.clone();
        let mut script = None;
        if let Some(word) = &execution.script_word
            && depth < SHELL_WRAPPER_DEPTH
            && self.left > 0
        {
            self.left -= 1;
            script = read_script_body(reads, word, base)?;
            command = script.as_ref().map(|(_, body)| body.clone());
        }
        if (execution.script_file && script.is_none())
            || (command.is_some() && depth >= SHELL_WRAPPER_DEPTH)
        {
            return Ok(ShellProgram::Opaque);
        }
        Ok(match command {
            Some(command) => ShellProgram::Text {
                command,
                script: script.map(|(path, _)| path),
            },
            None => ShellProgram::Absent,
        })
    }
}
