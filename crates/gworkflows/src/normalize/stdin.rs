//! Proof of the program text a shell reads from stdin (`_normalization_shell_stdin.py`).

use super::commands::{raw_shell_word_is_literal, shell_command_name};
use super::env::{UNRESOLVED_WRAPPER, strip_shell_wrappers};
use super::execution::{SCRIPT_BODY_LIMIT, SHELLS, shell_execution};
use super::segments::ShellSegment;
use super::shell::{
    ShellScan, ShellToken, is_shell_input_redirection_token, is_unquoted_shell_control_token,
    kept_after_redirections, strip_redirections,
};
use super::words::{UnwrapOptions, unwrap};

/// A token of a classified segment with its source word. `position` is the token's
/// index in the split token list, or `None` for a token the replacement created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StdinToken {
    pub(crate) token: ShellToken,
    pub(crate) raw: Option<String>,
    pub(crate) position: Option<usize>,
}

fn values(tokens: &[ShellToken]) -> Vec<String> {
    tokens.iter().map(|token| token.value.clone()).collect()
}

fn raw_is_literal(raw: &[String], position: usize) -> bool {
    // Python indexes the raw words by token identity; a missing word proves nothing.
    raw.get(position)
        .is_some_and(|word| raw_shell_word_is_literal(word))
}

/// Classify proven stdin like `-c`; keep opaque input an unknown write.
///
/// `segment` and `previous` come from splitting `scan.tokens`, so their positions index
/// both `scan.tokens` and `raw`, the source word of each scanned token. The replacement
/// is local to classification. The original scan still owns directory transitions,
/// source spans, heredocs and pipeline bookkeeping.
pub(crate) fn shell_stdin_arguments(
    segment: &ShellSegment,
    previous: Option<&ShellSegment>,
    scan: &ShellScan,
    raw: &[String],
) -> (Vec<StdinToken>, Vec<String>) {
    let tokens = &segment.tokens;
    // Python strips output redirections first, then input redirections.
    let output_stripped = strip_redirections(tokens, true);
    let plain = strip_redirections(&output_stripped, false);
    // xargs consumes stdin to build argv; it does not forward that stream as the shell's
    // program. Other execution wrappers preserve stdin.
    let parts = unwrap(
        &values(&plain),
        UnwrapOptions {
            stop_at_xargs: true,
            ..UnwrapOptions::default()
        },
    )
    .words;
    let unresolved = || {
        vec![ShellToken {
            value: UNRESOLVED_WRAPPER.to_owned(),
            quoted: false,
        }]
    };
    if parts
        .first()
        .is_some_and(|first| shell_command_name(first) == "xargs")
        && shell_execution(&parts, false, false).is_some()
    {
        // Runtime argv may add -c/program text or replace an existing -c word.
        // Stopping the stdin proof must not turn that program into plain execution.
        return replace_stdin_program(segment, unresolved(), raw);
    }
    let unchanged = || {
        let kept = segment
            .positions
            .iter()
            .zip(tokens)
            .map(|(&position, token)| StdinToken {
                token: token.clone(),
                raw: raw.get(position).cloned(),
                position: Some(position),
            })
            .collect();
        (kept, strip_shell_wrappers(&values(tokens)))
    };
    let inputs: Vec<usize> = (0..tokens.len())
        .filter(|&index| is_shell_input_redirection_token(&tokens[index]))
        .collect();
    let Some(shell) = parts
        .first()
        .map(|first| shell_command_name(first))
        .filter(|name| SHELLS.contains(name))
    else {
        return unchanged();
    };
    let piped = segment.separator_before.as_deref() == Some("|");
    let execution = shell_execution(&parts, !inputs.is_empty() || piped, false);
    if (inputs.is_empty() && !piped)
        || execution
            .as_ref()
            .is_none_or(|execution| execution.command.is_some() || execution.script_word.is_some())
    {
        return unchanged();
    }

    let mut source: Option<String> = None;
    if let [index] = inputs.as_slice() {
        let index = *index;
        if let Some(operand) = tokens.get(index + 1) {
            let operator = tokens[index].value.as_str();
            let stripped = operator.trim_start_matches(|ch: char| ch.is_ascii_digit());
            let descriptor = &operator[..operator.len() - stripped.len()];
            let operator = if matches!(descriptor, "" | "0") {
                stripped
            } else {
                ""
            };
            // Tokens and positions come from one split, so the entry exists; without
            // it the stdin stays unproven (Python would raise).
            let Some(&position) = segment.positions.get(index + 1) else {
                return unchanged();
            };
            if operator == "<<<" && raw_is_literal(raw, position) {
                source = Some(format!("{}\n", operand.value));
            } else if matches!(operator, "<<" | "<<-") {
                let bodies: Vec<_> = scan
                    .heredocs
                    .iter()
                    .filter(|body| body.opener == position)
                    .collect();
                if let [body] = bodies.as_slice()
                    && body.terminated
                    // Unquoted heredocs expand even single-quoted text. Without
                    // expansion or escape syntax the recorded text is exact.
                    && (body.quoted || !body.text.contains(['$', '`', '\\']))
                {
                    source = Some(format!("{}\n", body.text));
                }
            }
        }
    } else if inputs.is_empty() && piped && !segment.stderr_pipe {
        source = previous.and_then(|previous| literal_stdout(previous, raw));
    }

    // Startup/configuration options and positional parameters need their own proof.
    // Simple shell flags do not change how literal program text is read.
    if !safe_stdin_options(&parts[1..], shell) {
        source = None;
    }
    let replacement = match source {
        Some(source) if source.chars().count() <= SCRIPT_BODY_LIMIT => vec![
            ShellToken {
                value: parts[0].clone(),
                quoted: false,
            },
            ShellToken {
                value: "-c".to_owned(),
                quoted: false,
            },
            ShellToken {
                value: source,
                quoted: true,
            },
        ],
        _ => unresolved(),
    };
    replace_stdin_program(segment, replacement, raw)
}

fn replace_stdin_program(
    segment: &ShellSegment,
    replacement: Vec<ShellToken>,
    raw: &[String],
) -> (Vec<StdinToken>, Vec<String>) {
    let mut result: Vec<StdinToken> = replacement
        .into_iter()
        .map(|token| StdinToken {
            raw: Some(shlex_quote(&token.value)),
            token,
            position: None,
        })
        .collect();
    // Retain output redirections so the body and its output destinations both
    // participate in the mutation scope. Input data is never a file operand.
    let outputs = kept_after_redirections(&segment.tokens, false);
    let output_tokens: Vec<ShellToken> = outputs
        .iter()
        .map(|&index| segment.tokens[index].clone())
        .collect();
    // Redirections can precede the command, so select them by token identity.
    let positional = kept_after_redirections(&output_tokens, true);
    for (offset, &index) in outputs.iter().enumerate() {
        if !positional.contains(&offset) {
            let position = segment.positions[index];
            result.push(StdinToken {
                token: segment.tokens[index].clone(),
                raw: raw.get(position).cloned(),
                position: Some(position),
            });
        }
    }
    let values = result.iter().map(|item| item.token.value.clone()).collect();
    (result, values)
}

/// Python's `shlex.quote`.
fn shlex_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    let safe = |ch: char| ch.is_ascii_alphanumeric() || "_@%+=:,./-".contains(ch);
    if value.chars().all(safe) {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn literal_stdout(previous: &ShellSegment, raw: &[String]) -> Option<String> {
    let tokens = &previous.tokens;
    if tokens.iter().any(is_unquoted_shell_control_token) {
        return None;
    }
    let parts = unwrap(
        &values(tokens),
        UnwrapOptions {
            stop_at_xargs: true,
            ..UnwrapOptions::default()
        },
    )
    .words;
    let (command, arguments) = parts.split_first()?;
    if !previous
        .positions
        .iter()
        .all(|&position| raw_is_literal(raw, position))
    {
        return None;
    }
    match shell_command_name(command) {
        "echo" => {
            if arguments.iter().any(|argument| argument.contains('\\')) {
                return None;
            }
            let (arguments, newline) = match arguments.split_first() {
                Some((first, rest)) if first == "-n" => (rest, ""),
                _ => (arguments, "\n"),
            };
            if arguments
                .first()
                .is_some_and(|first| first.starts_with('-'))
            {
                return None;
            }
            Some(format!("{}{newline}", arguments.join(" ")))
        }
        "printf" => {
            let arguments = match arguments.split_first() {
                Some((first, rest)) if first == "--" => rest,
                _ => arguments,
            };
            literal_printf(arguments)
        }
        _ => None,
    }
}

pub(super) fn safe_stdin_options(options: &[String], shell: &str) -> bool {
    let mut options = options.iter().map(String::as_str);
    while let Some(option) = options.next() {
        if matches!(option, "--" | "-" | "--norc" | "--noprofile") {
            continue;
        }
        let Some(flags) = option.strip_prefix('-') else {
            return false;
        };
        if flags.is_empty() || !flags.chars().all(|flag| "seuxvoO".contains(flag)) {
            return false;
        }
        let mut flags = flags
            .chars()
            .filter(|&flag| shell != "zsh" || flag != 'O')
            .peekable();
        while let Some(flag) = flags.next() {
            let allowed: &[&str] = match flag {
                'o' => &["pipefail", "errexit", "nounset", "xtrace", "verbose"],
                'O' if matches!(shell, "bash" | "sh") => {
                    &["nullglob", "failglob", "globstar", "extglob"]
                }
                'O' => return false,
                _ => continue,
            };
            if flags.peek().is_some()
                || !options.next().is_some_and(|value| allowed.contains(&value))
            {
                return false;
            }
        }
    }
    true
}

pub(super) fn literal_printf(arguments: &[String]) -> Option<String> {
    let (format, values) = arguments.split_first()?;
    if format.starts_with('-') {
        return None;
    }
    let mut chunks = Vec::new();
    let mut format = format.chars();
    while let Some(ch) = format.next() {
        let chunk = match ch {
            '%' => match format.next()? {
                '%' => Some('%'),
                's' => None,
                _ => return None,
            },
            '\\' => Some(match format.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                '\\' => '\\',
                _ => return None,
            }),
            _ => Some(ch),
        };
        chunks.push(chunk);
    }
    if !values.is_empty() && chunks.iter().all(Option::is_some) {
        return None;
    }
    let mut result = String::new();
    let mut size = 0;
    let mut values = values.iter().peekable();
    loop {
        for &chunk in &chunks {
            if let Some(ch) = chunk {
                size += 1;
                if size > SCRIPT_BODY_LIMIT {
                    return None;
                }
                result.push(ch);
            } else if let Some(value) = values.next() {
                size += value.chars().count();
                if size > SCRIPT_BODY_LIMIT {
                    return None;
                }
                result.push_str(value);
            }
        }
        if values.peek().is_none() {
            return Some(result);
        }
    }
}
