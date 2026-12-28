use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    direct_pane_io: bool,
}

pub(super) fn admitted(hook: &str, input: &Value) -> bool {
    let Ok(home) = gobby_core::gobby_home() else {
        return false;
    };
    let client = home.join("bin/gclient");
    let recognized = match hook {
        "pretooluse" | "posttooluse" | "posttoolusefailure" | "beforetool" | "aftertool"
        | "aftertoolfailure" => one_call(input, &client),
        "posttoolbatch" => input["tool_calls"].as_array().is_some_and(|calls| {
            !calls.is_empty() && calls.iter().all(|call| one_call(call, &client))
        }),
        _ => false,
    };
    if !recognized {
        return false;
    }
    let Ok(metadata) = std::fs::symlink_metadata(&client) else {
        return false;
    };
    // SAFETY: geteuid reads the process identity without dereferencing input.
    let owner = unsafe { libc::geteuid() };
    if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o122 != 0o100 {
        return false;
    }
    enabled(&home, owner).unwrap_or_else(|_| {
        eprintln!("[Gobby] Direct pane outage setting is unreadable or invalid. Direct pane I/O is disabled.");
        false
    })
}

fn one_call(input: &Value, client: &Path) -> bool {
    let (command_field, fields): (&str, &[&str]) = match input["tool_name"].as_str() {
        Some("Bash") => (
            "command",
            &["command", "description", "timeout", "run_in_background"],
        ),
        Some("exec_command" | "functions.exec_command") => (
            "cmd",
            &[
                "cmd",
                "workdir",
                "yield_time_ms",
                "max_output_tokens",
                "tty",
            ],
        ),
        Some("run_shell_command") => ("command", &["command", "description", "dir"]),
        _ => return false,
    };
    let Some(args) = input["tool_input"].as_object() else {
        return false;
    };
    if args.keys().any(|field| !fields.contains(&field.as_str())) {
        return false;
    }
    let Some(command) = args.get(command_field).and_then(Value::as_str) else {
        return false;
    };
    // Only literal argv. Reject syntax before lexing so it cannot disappear into words.
    if command.len() > 8192
        || command.contains(|c: char| c.is_control() || "|&;<>$`(){}[]*?~#!\\".contains(c))
    {
        return false;
    }
    let Some(argv) = shlex::split(command) else {
        return false;
    };
    let [program, verb, tail @ ..] = argv.as_slice() else {
        return false;
    };
    if client.as_os_str() != program.as_str() {
        return false;
    }
    match verb.as_str() {
        "capture-pane" => matches!(tail, [reference, options @ ..]
            if is_reference(reference) && capture_options(options)),
        "send-keys" => matches!(tail, [reference, text, options @ ..]
            if is_reference(reference) && !text.is_empty() && !text.starts_with('-')
                && send_options(options)),
        _ => false,
    }
}

fn capture_options(options: &[String]) -> bool {
    let (lines, count) = match options {
        [direct] => return direct == "--direct",
        [direct, lines, count] if direct == "--direct" => (lines, count),
        [lines, count, direct] if direct == "--direct" => (lines, count),
        _ => return false,
    };
    lines == "--lines"
        && count.bytes().all(|byte| byte.is_ascii_digit())
        && count.parse::<u32>().is_ok_and(|number| number > 0)
}

fn send_options(options: &[String]) -> bool {
    match options {
        [direct] => direct == "--direct",
        [first, second] => {
            (first == "--direct" && second == "--enter")
                || (first == "--enter" && second == "--direct")
        }
        _ => false,
    }
}

fn is_reference(reference: &str) -> bool {
    uuid::Uuid::parse_str(reference).is_ok()
        || (reference.split(':').count() == 4
            && reference.split(':').all(|part| part.parse::<u32>().is_ok()))
}

fn enabled(home: &Path, owner: u32) -> io::Result<bool> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(home.join("hook-outage.json"))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != owner
        || metadata.mode() & 0o777 != 0o600
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe outage setting",
        ));
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    if bytes.len() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "outage setting too large",
        ));
    }
    Ok(serde_json::from_slice::<Settings>(&bytes)?.direct_pane_io)
}
