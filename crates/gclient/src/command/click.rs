//! Shared argument handling and diagnostics for Click-compatible operator verbs.

use super::operator::{escape_terminal_text, OperatorOutput};
use super::option_suggestion::no_such_option;

/// The command path after `gobby` and its complete usage line.
pub(crate) struct Click<'a> {
    pub(crate) command: &'a str,
    pub(crate) usage: &'a str,
}

/// A valued option. A short spelling is supplied only when the caller retains one.
pub(crate) struct ValueOption {
    pub(crate) long: &'static str,
    pub(crate) short: Option<&'static str>,
}

#[derive(Default)]
pub(crate) struct Arguments<'a> {
    pub(crate) positions: Vec<&'a str>,
    switches: Vec<&'a str>,
    values: Vec<(&'static str, &'a str)>,
}

impl<'a> Arguments<'a> {
    pub(crate) fn has(&self, name: &str) -> bool {
        self.switches.contains(&name)
    }

    pub(crate) fn last_switch(&self, on: &str, off: &str) -> Option<bool> {
        self.switches
            .iter()
            .rev()
            .find(|&&name| name == on || name == off)
            .map(|&name| name == on)
    }

    pub(crate) fn value(&self, name: &str) -> Option<&'a str> {
        self.values(name).last()
    }

    pub(crate) fn values<'b>(&'b self, name: &'b str) -> impl Iterator<Item = &'a str> + 'b {
        self.values
            .iter()
            .filter(move |(option, _)| *option == name)
            .map(|(_, value)| *value)
    }
}

impl Click<'_> {
    pub(crate) fn help(&self, body: &str) -> OperatorOutput {
        OperatorOutput {
            stdout: format!("{}{body}", self.usage),
            ..OperatorOutput::default()
        }
    }

    pub(crate) fn subcommand<'a>(
        &self,
        arguments: &'a [String],
        help: &str,
    ) -> Result<(&'a str, &'a [String]), OperatorOutput> {
        let (arguments, terminated) = match arguments {
            [word, rest @ ..] if word == "--" => (rest, true),
            _ => (arguments, false),
        };
        let Some((name, rest)) = arguments.split_first() else {
            return Err(OperatorOutput {
                exit: 2,
                stderr: format!("{}{help}", self.usage),
                ..OperatorOutput::default()
            });
        };
        if !terminated && is_option(name) {
            self.parse(&arguments[..1], &[], &[])?;
            return Err(self.help(help));
        }
        Ok((name, rest))
    }

    pub(crate) fn parse<'a>(
        &self,
        arguments: &'a [String],
        switches: &[&str],
        values: &[ValueOption],
    ) -> Result<Arguments<'a>, OperatorOutput> {
        self.parse_options(arguments, switches, values, false)
    }

    pub(crate) fn parse_options<'a>(
        &self,
        arguments: &'a [String],
        switches: &[&str],
        values: &[ValueOption],
        usage_on_missing_value: bool,
    ) -> Result<Arguments<'a>, OperatorOutput> {
        let mut parsed = Arguments::default();
        let mut words = arguments.iter().map(String::as_str);
        while let Some(word) = words.next() {
            if word == "--" {
                parsed.positions.extend(words);
                break;
            }
            if !is_option(word) {
                parsed.positions.push(word);
                continue;
            }
            let (name, attached) = split_option(word);
            if let Some(option) = values
                .iter()
                .find(|option| option.long == name || option.short == Some(name))
            {
                let value = attached.or_else(|| words.next()).ok_or_else(|| {
                    if usage_on_missing_value {
                        self.usage_error(&format!("Option '{name}' requires an argument."))
                    } else {
                        option_value_error(name, "requires an argument")
                    }
                })?;
                parsed.values.push((option.long, value));
            } else if name == "--help" || switches.contains(&name) {
                if attached.is_some() {
                    return Err(option_value_error(name, "does not take a value"));
                }
                parsed.switches.push(name);
            } else {
                let long_options: Vec<_> = std::iter::once("--help")
                    .chain(switches.iter().copied())
                    .chain(values.iter().map(|option| option.long))
                    .filter(|option| option.starts_with("--"))
                    .collect();
                return Err(self.usage_error(&no_such_option(name, &long_options)));
            }
        }
        Ok(parsed)
    }

    pub(crate) fn exact_positions(
        &self,
        positions: &[&str],
        names: &[&str],
    ) -> Result<(), OperatorOutput> {
        if let Some(name) = names.get(positions.len()) {
            return Err(self.usage_error(&format!("Missing argument '{name}'.")));
        }
        let extra = &positions[names.len()..];
        if !extra.is_empty() {
            return Err(self.extra_arguments(extra));
        }
        Ok(())
    }

    pub(crate) fn unknown_command(&self, name: &str) -> OperatorOutput {
        self.usage_error(&format!("No such command '{name}'."))
    }

    pub(crate) fn extra_arguments(&self, extra: &[&str]) -> OperatorOutput {
        let noun = if extra.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        self.usage_error(&format!(
            "Got unexpected extra {noun} ({})",
            extra.join(" ")
        ))
    }

    pub(crate) fn usage_error(&self, message: &str) -> OperatorOutput {
        let message = escape_terminal_text(message);
        let Self { command, usage } = self;
        OperatorOutput {
            exit: 2,
            stderr: format!("{usage}Try 'gobby {command} --help' for help.\n\nError: {message}\n"),
            ..OperatorOutput::default()
        }
    }
}

pub(crate) fn is_option(word: &str) -> bool {
    word.starts_with('-') && word != "-"
}

pub(crate) fn split_option(word: &str) -> (&str, Option<&str>) {
    if word.starts_with("--") {
        return word
            .split_once('=')
            .map_or((word, None), |(name, value)| (name, Some(value)));
    }
    // Report the first option in an unrecognized short cluster.
    let Some((end, _)) = word.char_indices().nth(2) else {
        return (word, None);
    };
    (&word[..end], Some(&word[end..]))
}

pub(crate) fn option_value_error(option: &str, problem: &str) -> OperatorOutput {
    let option = escape_terminal_text(option);
    let problem = escape_terminal_text(problem);
    OperatorOutput {
        exit: 2,
        stderr: format!("Error: Option '{option}' {problem}.\n"),
        ..OperatorOutput::default()
    }
}
