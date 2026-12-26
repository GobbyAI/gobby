use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Output;

use super::unit_text::{invalid_value, is_home_setting, UnitHome};
use super::{Manager, Verb};

const LABEL: &str = "com.gobby.daemon";

fn domain() -> String {
    // SAFETY: getuid takes no arguments and has no caller preconditions.
    format!("gui/{}", unsafe { libc::getuid() })
}

fn target() -> String {
    format!("{}/{LABEL}", domain())
}

fn run(manager: &mut Manager<'_>, args: &[&OsStr]) -> io::Result<Output> {
    manager(Path::new("/bin/launchctl"), args)
}

fn missing(output: &Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    stderr.contains("no such process")
        || stderr.contains("could not find service")
        || stderr.contains("could not find specified service")
        || stderr.contains("service is not loaded")
        || stderr.contains("service not found")
}

fn checked(output: Output) -> io::Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other("launchctl failed"))
    }
}

pub(super) fn unload(manager: &mut Manager<'_>) -> io::Result<()> {
    let output = run(manager, &[OsStr::new("bootout"), OsStr::new(&target())])?;
    if missing(&output) {
        return Ok(());
    }
    checked(output)
}

pub(super) fn stop_settled(manager: &mut Manager<'_>) -> io::Result<bool> {
    let target = target();
    let reply = run(manager, &[OsStr::new("print"), OsStr::new(&target)])?;
    Ok(!reply.status.success() && missing(&reply))
}

pub(super) fn change(verb: Verb, unit: &Path, manager: &mut Manager<'_>) -> io::Result<()> {
    match verb {
        Verb::Install | Verb::Enable => {
            checked(run(
                manager,
                &[OsStr::new("enable"), OsStr::new(&target())],
            )?)?;
            bootstrap(unit, manager)
        }
        Verb::Disable | Verb::Uninstall => unload(manager),
        Verb::Status => unreachable!(),
    }
}

fn bootstrap(unit: &Path, manager: &mut Manager<'_>) -> io::Result<()> {
    checked(run(
        manager,
        &[
            OsStr::new("bootstrap"),
            OsStr::new(&domain()),
            unit.as_os_str(),
        ],
    )?)
}

pub(super) fn state(manager: &mut Manager<'_>) -> io::Result<&'static str> {
    let output = run(manager, &[OsStr::new("print"), OsStr::new(&target())])?;
    if !output.status.success() {
        return if missing(&output) {
            Ok("disabled")
        } else {
            Err(io::Error::other("launchctl status failed"))
        };
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.lines().any(|line| line.trim() == "state = running") {
        Ok("running")
    } else {
        Ok("enabled, not running")
    }
}

pub(super) fn start(unit: &Path, loaded: bool, manager: &mut Manager<'_>) -> io::Result<()> {
    if loaded {
        checked(run(
            manager,
            &[OsStr::new("kickstart"), OsStr::new(&target())],
        )?)
    } else {
        bootstrap(unit, manager)
    }
}

pub(super) fn configured_home(content: &str) -> io::Result<UnitHome> {
    // Accept the generated XML form. Reject constructs that could hide an
    // alternate environment key from this inspection.
    if !content.contains("<plist ")
        || !content.trim_end().ends_with("</plist>")
        || content.matches("<!").count() != content.matches("<!DOCTYPE plist PUBLIC").count()
    {
        return Err(invalid_value());
    }
    let mut rest = content;
    let mut environment = None;
    while let Some((_, key)) = rest.split_once("<key") {
        let (name, after_key) = key
            .strip_prefix('>')
            .and_then(|key| key.split_once("</key>"))
            .ok_or_else(invalid_value)?;
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(invalid_value());
        }
        rest = after_key;
        if name == "EnvironmentVariables" {
            let end = after_key
                .trim_start()
                .strip_prefix("<dict>")
                .and_then(|dict| dict.split_once("</dict>"))
                .ok_or_else(invalid_value)?;
            if environment.replace(end.0).is_some() {
                return Err(invalid_value());
            }
            rest = end.1;
        }
    }
    let mut home = UnitHome::default();
    let mut pairs = environment.unwrap_or_default().trim();
    while !pairs.is_empty() {
        let (key, value) = pairs
            .strip_prefix("<key>")
            .and_then(|pairs| pairs.split_once("</key>"))
            .ok_or_else(invalid_value)?;
        let (value, next) = value
            .trim_start()
            .strip_prefix("<string>")
            .and_then(|value| value.split_once("</string>"))
            .ok_or_else(invalid_value)?;
        if !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || value.contains('<')
        {
            return Err(invalid_value());
        }
        if is_home_setting(key) {
            home.assignment(key, unescape(value)?)?;
        }
        pairs = next.trim_start();
    }
    Ok(home)
}

fn unescape(mut text: &str) -> io::Result<String> {
    let mut value = String::new();
    while let Some((literal, escape)) = text.split_once('&') {
        value.push_str(literal);
        let (escape, rest) = escape.split_once(';').ok_or_else(invalid_value)?;
        value.push(match escape {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => return Err(invalid_value()),
        });
        text = rest;
    }
    value.push_str(text);
    Ok(value)
}

pub(super) fn loaded_home(manager: &mut Manager<'_>) -> io::Result<Option<UnitHome>> {
    let output = run(manager, &[OsStr::new("print"), OsStr::new(&target())])?;
    if !output.status.success() {
        return if missing(&output) {
            Ok(None)
        } else {
            Err(invalid_value())
        };
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| invalid_value())?;
    if !text.trim_start().starts_with(&format!("{} = {{", target())) {
        return Err(invalid_value());
    }
    let mut home = UnitHome::default();
    for line in text.lines().map(str::trim) {
        if let Some((key, value)) = line.split_once(" => ") {
            home.assignment(key, value.to_owned())?;
        } else if line.split_whitespace().next().is_some_and(is_home_setting) {
            return Err(invalid_value());
        }
    }
    Ok(Some(home))
}
