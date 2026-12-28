use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::Output;

use gobby_core::service_manager::{SYSTEMCTL, SYSTEMD_UNIT as UNIT};

use super::unit_text::{UnitHome, invalid_value, is_home_setting};
use super::{Manager, Verb};

fn run(manager: &mut Manager<'_>, args: &[&str]) -> io::Result<Output> {
    let args: Vec<_> = std::iter::once("--user")
        .chain(args.iter().copied())
        .map(OsStr::new)
        .collect();
    manager(Path::new(SYSTEMCTL), &args)
}

fn checked(output: Output) -> io::Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other("systemctl failed"))
    }
}

pub(super) fn reload(manager: &mut Manager<'_>) -> io::Result<()> {
    checked(run(manager, &["daemon-reload"])?)
}

pub(super) fn change(verb: Verb, unit: &Path, manager: &mut Manager<'_>) -> io::Result<()> {
    let command = match verb {
        Verb::Install | Verb::Enable => "enable",
        Verb::Disable | Verb::Uninstall => "disable",
        Verb::Status => unreachable!(),
    };
    let target = if verb == Verb::Install {
        unit.to_str().ok_or_else(invalid_value)?
    } else {
        UNIT
    };
    checked(run(manager, &[command, "--now", target])?)
}

pub(super) fn state(manager: &mut Manager<'_>) -> io::Result<&'static str> {
    let active = run(manager, &["is-active", UNIT])?;
    if active.status.success() {
        return Ok("running");
    }
    let enabled = run(manager, &["is-enabled", UNIT])?;
    if enabled.status.success() {
        return Ok("enabled, not running");
    }
    match String::from_utf8_lossy(&enabled.stdout).trim() {
        "disabled" | "masked" => Ok("disabled"),
        _ => Err(io::Error::other("systemctl status failed")),
    }
}

pub(super) fn control(command: &str, manager: &mut Manager<'_>) -> io::Result<()> {
    checked(run(manager, &[command, UNIT])?)
}

pub(super) fn stop_settled(manager: &mut Manager<'_>) -> io::Result<bool> {
    let state = run(manager, &["show", "--property=ActiveState", UNIT])?;
    if !state.status.success()
        || !matches!(
            state.stdout.trim_ascii(),
            b"ActiveState=inactive" | b"ActiveState=failed"
        )
    {
        return Ok(false);
    }
    let jobs = run(manager, &["list-jobs", "--no-pager", "--no-legend", UNIT])?;
    Ok(jobs.status.success() && jobs.stdout.trim_ascii().is_empty())
}

pub(super) fn configured_home(content: &str) -> io::Result<UnitHome> {
    let mut home = UnitHome::default();
    let mut service = false;
    let mut seen_service = false;
    for line in content.lines().map(str::trim) {
        if line.starts_with(['#', ';']) || line.is_empty() {
            continue;
        }
        if line.ends_with('\\') || line.starts_with('.') {
            return Err(invalid_value());
        }
        if line.starts_with('[') {
            service = line == "[Service]";
            if service && std::mem::replace(&mut seen_service, true) {
                return Err(invalid_value());
            }
        } else if service {
            let (key, value) = line.split_once('=').ok_or_else(invalid_value)?;
            match key.trim() {
                "Environment" if !value.trim().is_empty() => {
                    assignments(&mut home, value, true)?;
                }
                "Environment" | "EnvironmentFile" | "PassEnvironment" | "UnsetEnvironment" => {
                    return Err(invalid_value());
                }
                _ => (),
            }
        }
    }
    if !seen_service {
        return Err(invalid_value());
    }
    Ok(home)
}

pub(super) fn loaded_home(manager: &mut Manager<'_>) -> io::Result<Option<UnitHome>> {
    let output = run(
        manager,
        &[
            "show",
            "--all",
            "--property=LoadState,Environment,EnvironmentFiles,PassEnvironment,UnsetEnvironment,DropInPaths",
            UNIT,
        ],
    )?;
    let text = std::str::from_utf8(&output.stdout).map_err(|_| invalid_value())?;
    let mut state = None;
    let mut environment = None;
    for line in text.lines() {
        let (key, value) = line.split_once('=').ok_or_else(invalid_value)?;
        match key {
            "LoadState" if state.is_none() => state = Some(value),
            "Environment" if environment.is_none() => environment = Some(value),
            "EnvironmentFiles" | "PassEnvironment" | "UnsetEnvironment" | "DropInPaths"
                if value.is_empty() => {}
            _ => return Err(invalid_value()),
        }
    }
    if state == Some("not-found") {
        return Ok(None);
    }
    if !output.status.success() || state != Some("loaded") {
        return Err(invalid_value());
    }
    let mut home = UnitHome::default();
    assignments(&mut home, environment.ok_or_else(invalid_value)?, false)?;
    Ok(Some(home))
}

fn assignments(home: &mut UnitHome, text: &str, specifiers: bool) -> io::Result<()> {
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let (word, remainder) = word(rest)?;
        let (key, value) = word.split_once('=').ok_or_else(invalid_value)?;
        if is_home_setting(key) {
            let value = if specifiers {
                let mut sections = value.split("%%");
                let mut decoded = sections.next().unwrap_or_default().to_owned();
                if decoded.contains('%') {
                    return Err(invalid_value());
                }
                for section in sections {
                    if section.contains('%') {
                        return Err(invalid_value());
                    }
                    decoded.push('%');
                    decoded.push_str(section);
                }
                decoded
            } else {
                value.to_owned()
            };
            home.assignment(key, value)?;
        }
        rest = remainder.trim_start();
    }
    Ok(())
}

fn word(text: &str) -> io::Result<(String, &str)> {
    let mut value = String::new();
    let mut chars = text.char_indices();
    let mut quote = None;
    while let Some((offset, ch)) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some((_, ch @ ('\\' | '"' | '\'' | ' '))) => value.push(ch),
                _ => return Err(invalid_value()),
            },
            ch @ ('"' | '\'') if quote.is_none() => quote = Some(ch),
            ch if quote == Some(ch) => quote = None,
            ch if ch.is_whitespace() && quote.is_none() => return Ok((value, &text[offset..])),
            ch => value.push(ch),
        }
    }
    if quote.is_some() {
        return Err(invalid_value());
    }
    Ok((value, ""))
}
