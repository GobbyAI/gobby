//! Bind rule arguments to the native shell command classifiers.

use crate::condition::helpers::{bind, paths::field, text};
use crate::condition::value::Value;
use crate::condition::{Args, HelperError};
use crate::matching::command_sets_environment;
use crate::normalize::pyre::py_strip;
use crate::normalize::python_source::parse_module;
use crate::normalize::{LaunchVerdict, provider_launch_verdict};

pub(super) fn provider_launch(args: &Args) -> Result<Value, HelperError> {
    let [tool, input] = bind(args, &["tool_name", "tool_input"])?;
    let Some(tool) = text(&tool) else {
        return Ok(Value::Bool(false));
    };
    let command = ["command", "cmd"].into_iter().find_map(|key| {
        field(&input, key)
            .and_then(text)
            .filter(|command| !py_strip(command).is_empty())
    });
    Ok(Value::Bool(command.is_some_and(|command| {
        provider_launch_verdict(tool, command, 0, parse_module) != LaunchVerdict::Allow
    })))
}

pub(super) fn environment(args: &Args) -> Result<Value, HelperError> {
    let [command, variable] = bind(args, &["command", "variable"])?;
    let Some(command) = text(&command).filter(|command| !py_strip(command).is_empty()) else {
        return Ok(Value::Bool(false));
    };
    let variable = text(&variable).ok_or(HelperError::Exception)?;
    Ok(Value::Bool(command_sets_environment(command, variable)))
}
