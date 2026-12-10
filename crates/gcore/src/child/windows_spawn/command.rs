//! What CreateProcessW is given for a Windows child: the resolved program, its command line by
//! the C runtime's or `cmd.exe`'s rules, and the environment block.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

use super::super::run::ChildError;
use super::super::{LookupMode, ProviderEnvironment, resolve_executable};

/// The absolute program: a literal absolute path, or the first absolute match in the child's
/// own `PATH`, and whether it is a batch file. No current-directory or relative entry is
/// searched.
pub(super) fn program_path(
    program: &OsStr,
    cwd: &Path,
    env: &ProviderEnvironment,
    batch_file: bool,
) -> Result<(std::path::PathBuf, bool), ChildError> {
    if program.is_empty() {
        return Err(ChildError::InvalidSpec);
    }
    let path = env
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value.as_os_str());
    let resolved = resolve_executable(program, cwd, path, LookupMode::AbsolutePathOnly)
        .ok_or(ChildError::ExecutableNotFound)?;
    let resolved = std::path::PathBuf::from(resolved);
    let extension = resolved
        .extension()
        .map(|extension| extension.to_ascii_lowercase());
    // Batch files reparse their arguments through cmd.exe: only a spec that allows them gets
    // std's batch quoting; every other caller launches cmd.exe explicitly.
    let batch = matches!(extension.as_deref(), Some(name) if name == "bat" || name == "cmd");
    if batch && !batch_file {
        return Err(ChildError::InvalidSpec);
    }
    if !resolved.is_file() {
        return Err(ChildError::ExecutableNotFound);
    }
    Ok((resolved, batch))
}

/// `cmd.exe` in the system directory, NUL-terminated, found as std finds it (`command_prompt`
/// in `library/std/src/sys/process/windows.rs`); never from `ComSpec` or `PATH`.
pub(super) fn command_prompt() -> Result<Vec<u16>, ChildError> {
    let mut buffer = vec![0_u16; 261];
    loop {
        let capacity = u32::try_from(buffer.len()).map_err(|_| ChildError::LaunchFailed)?;
        // SAFETY: the buffer holds `capacity` units, and the call writes at most that many.
        let written = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), capacity) } as usize;
        if written == 0 {
            return Err(ChildError::LaunchFailed);
        }
        if written < buffer.len() {
            buffer.truncate(written);
            break;
        }
        // Too small: `written` is the size needed, its NUL included.
        buffer.resize(written, 0);
    }
    buffer.extend("\\cmd.exe".encode_utf16().chain([0]));
    Ok(buffer)
}

const QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;

/// The `cmd.exe` command line that runs batch file `script` with `args`, ported from std's
/// `make_bat_command_line` and `append_bat_arg` (`library/std/src/sys/args/windows.rs`, Rust
/// 1.97.0) without forced quoting, NUL-terminated. Refused like std: a script name holding a
/// quote or ending in a backslash, and an argument holding a line break, which could end the
/// command early. Also refused: a NUL anywhere, a verbatim (`\\?\`) script path, which std
/// rewrites and `cmd.exe` cannot run, and a script path holding a control character, `%` or
/// `!`. The path goes to `cmd.exe` quoted and unescaped: inside quotes `&|<>()^` stay literal,
/// but `%VAR%` still expands (and `!VAR!` would under delayed expansion).
pub(super) fn batch_command_line(script: &Path, args: &[OsString]) -> Result<Vec<u16>, ChildError> {
    let script: Vec<u16> = script.as_os_str().encode_wide().collect();
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    let expandable = |unit: u16| {
        unit < 0x20 || unit == 0x7f || unit == u16::from(b'%') || unit == u16::from(b'!')
    };
    if script.iter().any(|&unit| expandable(unit))
        || script.contains(&QUOTE)
        || script.last() == Some(&BACKSLASH)
        || script.starts_with(&verbatim)
    {
        return Err(ChildError::InvalidSpec);
    }
    // The whole command sits in one extra pair of quotes, closed after the last argument.
    let mut line: Vec<u16> = "cmd.exe /e:ON /v:OFF /d /c \"".encode_utf16().collect();
    line.push(QUOTE);
    line.extend(&script);
    line.push(QUOTE);
    for arg in args {
        let arg: Vec<u16> = arg.encode_wide().collect();
        if arg
            .iter()
            .any(|&unit| unit == 0 || unit == u16::from(b'\r') || unit == u16::from(b'\n'))
        {
            return Err(ChildError::InvalidSpec);
        }
        line.push(u16::from(b' '));
        append_batch_arg(&mut line, &arg);
    }
    line.push(QUOTE);
    line.push(0);
    Ok(line)
}

/// std's `append_bat_arg` over UTF-16 units: an unpaired surrogate is no character, so it never
/// asks for quotes, as std's code-point walk skips it.
fn append_batch_arg(line: &mut Vec<u16>, arg: &[u16]) {
    // Every ASCII symbol is quoted unless known to be safe, and so is every control character.
    const UNQUOTED: &str = r"#$*+-./:?@\_";
    let quote = arg.is_empty()
        || arg.last() == Some(&BACKSLASH)
        || arg.iter().any(|&unit| {
            char::from_u32(u32::from(unit)).is_some_and(|character| {
                (character.is_ascii()
                    && !(character.is_ascii_alphanumeric() || UNQUOTED.contains(character)))
                    || character.is_control()
            })
        });
    if quote {
        line.push(QUOTE);
    }
    // A backslash is escaped only before a quote, and a quote is escaped by doubling it.
    let mut backslashes = 0_usize;
    for &unit in arg {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                line.push(QUOTE);
            } else if unit == u16::from(b'%') || unit == u16::from(b'\r') {
                // `%%cd:~,` expands to nothing and keeps cmd.exe from expanding `%VAR%`.
                line.extend("%%cd:~,".encode_utf16());
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if quote {
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
}

pub(super) fn wide_z(text: &OsStr) -> Result<Vec<u16>, ChildError> {
    let mut wide: Vec<u16> = text.encode_wide().collect();
    if wide.contains(&0) {
        return Err(ChildError::InvalidSpec);
    }
    wide.push(0);
    Ok(wide)
}

/// The command line by the Microsoft C runtime's parsing rules: the program quoted whole, each
/// argument quoted when empty or holding a space, a tab or a quote, with backslashes doubled
/// only before a quote.
pub(super) fn command_line(program: &Path, args: &[OsString]) -> Result<Vec<u16>, ChildError> {
    let program: Vec<u16> = program.as_os_str().encode_wide().collect();
    if program.contains(&u16::from(b'"')) || program.contains(&0) {
        return Err(ChildError::InvalidSpec);
    }
    let mut line = vec![u16::from(b'"')];
    line.extend(&program);
    line.push(u16::from(b'"'));
    for arg in args {
        let arg: Vec<u16> = arg.encode_wide().collect();
        if arg.contains(&0) {
            return Err(ChildError::InvalidSpec);
        }
        line.push(u16::from(b' '));
        let quote = arg.is_empty()
            || arg
                .iter()
                .any(|unit| [u16::from(b' '), u16::from(b'\t'), u16::from(b'"')].contains(unit));
        if !quote {
            line.extend(&arg);
            continue;
        }
        line.push(u16::from(b'"'));
        let mut backslashes = 0_usize;
        for unit in arg {
            if unit == u16::from(b'\\') {
                backslashes += 1;
                continue;
            }
            let repeat = if unit == u16::from(b'"') {
                backslashes * 2 + 1
            } else {
                backslashes
            };
            line.extend(std::iter::repeat_n(u16::from(b'\\'), repeat));
            line.push(unit);
            backslashes = 0;
        }
        line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes * 2));
        line.push(u16::from(b'"'));
    }
    line.push(0);
    Ok(line)
}

/// The Unicode environment block: `key=value` entries sorted without case, each NUL-terminated,
/// then a final NUL. Keys are nonempty and hold no `=` past their first unit.
pub(super) fn environment_block(env: &ProviderEnvironment) -> Result<Vec<u16>, ChildError> {
    let mut entries: Vec<(Vec<u16>, Vec<u16>)> = env
        .iter()
        .map(|(key, value)| (key.encode_wide().collect(), value.encode_wide().collect()))
        .collect();
    let upper = |key: &[u16]| -> Vec<u16> {
        String::from_utf16_lossy(key)
            .to_uppercase()
            .encode_utf16()
            .collect()
    };
    entries.sort_by_cached_key(|(key, _)| upper(key));
    let mut block = Vec::new();
    for (key, value) in entries {
        let bad_key = key.is_empty()
            || key.contains(&0)
            || key.iter().skip(1).any(|unit| *unit == u16::from(b'='));
        if bad_key || value.contains(&0) {
            return Err(ChildError::InvalidSpec);
        }
        block.extend(key);
        block.push(u16::from(b'='));
        block.extend(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    Ok(block)
}
