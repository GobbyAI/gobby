//! Track when bytes fetched by a shell command can reach an executable position.

use std::collections::BTreeSet;

use crate::condition::value::Value;
use crate::condition::{Args, HelperError};
use crate::normalize::cwd::SHELL_WRAPPER_DEPTH;
use crate::normalize::{
    Reading, ShellParseError, shell_command_name, shell_input_scripts, wrapper_scripts,
};

use super::bind;

macro_rules! regexes {
    ($($vis:vis $name:ident: $pattern:literal;)*) => {
        $($vis static $name: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new($pattern).expect(concat!(stringify!($name), " is a valid pattern"))
        });)*
    };
}

mod preflight;
mod shell;

use preflight::Preflight;
use shell::{
    ASSIGNMENT, Capture, Captures, DECLARATIONS, FETCHERS, FULL_NAME, NAME, REDIRECTION, Script,
    StageWords, capture_words, check_input_length, data_argument, data_consumer, declaration_data,
    environment_wrapper, file_key, interpreter, output_files, possible_fetch,
};

enum ScanError {
    Parse,
    LengthLimit,
}

impl From<ShellParseError> for ScanError {
    fn from(_: ShellParseError) -> Self {
        Self::Parse
    }
}

type ScanResult<T> = Result<T, ScanError>;
type Names = BTreeSet<String>;

regexes! {
    RESTRICTED_MODES: r"\A-[a-zA-Z]*[inaA][a-zA-Z]*\z";
    DUPLICATION_PREFIX: r"\A\d*<&\z";
    DUPLICATION: r"\A(\d*)<&(\d+)-?\z";
    NUMERIC_TEST: r"[\s\x1c-\x1f]-(?:eq|ne|lt|le|gt|ge)[\s\x1c-\x1f]";
    ARRAY_REFERENCE: r"[A-Za-z_][\p{L}\p{N}_]*\[";
}
const NUMERIC_OPTIONS: &[&str] = &["-eq", "-ne", "-lt", "-le", "-gt", "-ge"];

pub(super) fn evaluate(args: &Args) -> Result<Value, HelperError> {
    let [command] = bind(args, &["command"])?;
    let Value::Str(command) = command else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(classify(&command)))
}

fn classify(command: &str) -> bool {
    if command.is_empty() {
        return false;
    }
    if check_input_length(command).is_err() {
        return true;
    }
    let mut preflight = Preflight::default();
    let result = preflight.scan(command, 0).and_then(|()| {
        if preflight.fetch && (preflight.deferred || preflight.descriptor) {
            return Ok(true);
        }
        analyze(command, &mut State::default(), &mut Names::new(), 0, false)
            .map(|result| result.blocked)
    });
    match result {
        Ok(blocked) => blocked,
        Err(ScanError::LengthLimit) => true,
        Err(ScanError::Parse) => preflight.fetch || possible_fetch(command),
    }
}

#[derive(Clone, Default)]
struct State {
    variables: Names,
    exported: Names,
    restricted: Names,
    fds: Names,
}

#[derive(Default)]
struct Flow {
    output: bool,
    blocked: bool,
}

impl Flow {
    const BLOCKED: Self = Self {
        output: false,
        blocked: true,
    };

    fn output(output: bool) -> Self {
        Self {
            output,
            blocked: false,
        }
    }
}

fn names_intersect(text: &str, names: &Names) -> bool {
    NAME.find_iter(text)
        .any(|name| names.contains(name.as_str()))
}

fn capture_result(
    capture: &Capture,
    state: &State,
    files: &mut Names,
    depth: usize,
) -> ScanResult<Flow> {
    if capture.variable {
        if FULL_NAME.is_match(&capture.body) {
            return Ok(Flow::output(state.variables.contains(&capture.body)));
        }
        if depth > SHELL_WRAPPER_DEPTH {
            return Ok(Flow {
                blocked: possible_fetch(&capture.body) || !state.variables.is_empty(),
                ..Flow::default()
            });
        }
        let (_, nested) = capture_words(&capture.body, None)?;
        let mut output = false;
        for (_, child) in &nested {
            let result = capture_result(child, state, files, depth + 1)?;
            if result.blocked {
                return Ok(result);
            }
            output |= result.output;
        }
        return Ok(Flow {
            output,
            blocked: names_intersect(&capture.body, &state.variables)
                || (capture.body.starts_with(['!', '(']) && !state.variables.is_empty()),
        });
    }
    let result = analyze(&capture.body, &mut state.clone(), files, depth + 1, false)?;
    if capture.arithmetic && (result.output || names_intersect(&capture.body, &state.variables)) {
        return Ok(Flow::BLOCKED);
    }
    Ok(result)
}

fn declared_names(words: &[String]) -> impl Iterator<Item = &str> {
    words
        .iter()
        .skip(1)
        .filter_map(|word| word.split('=').next())
        .filter(|name| FULL_NAME.is_match(name))
}

fn restricted_names(words: &[String]) -> impl Iterator<Item = &str> {
    let restricted = words
        .first()
        .is_some_and(|word| DECLARATIONS.contains(&word.as_str()))
        && words
            .iter()
            .skip(1)
            .any(|word| RESTRICTED_MODES.is_match(word));
    declared_names(words).filter(move |_| restricted)
}

fn export_declaration(name: &str, words: &[String]) -> bool {
    name == "export"
        || (DECLARATIONS.contains(&name)
            && words[1..]
                .iter()
                .any(|word| word.starts_with('-') && word.contains('x')))
}

fn mark_descriptor(fd: &str, state: &mut State, files: &mut Names) -> bool {
    let fd = if fd.is_empty() { "0" } else { fd };
    state.fds.insert(fd.to_owned());
    files.insert(format!("/dev/fd/{fd}"));
    if fd == "0" {
        files.insert("/dev/stdin".to_owned());
    }
    fd == "0"
}

fn read_remote_stdin(
    tokens: &[&crate::normalize::ShellToken],
    results: &[(&str, &Capture, Flow)],
    state: &mut State,
    files: &mut Names,
) -> bool {
    let mut stdin_remote = false;
    for (index, token) in tokens.iter().enumerate().filter(|(_, token)| !token.quoted) {
        let operand = tokens.get(index + 1).map(|token| token.value.as_str());
        let value = token.value.as_str();
        let combined;
        let duplication = if DUPLICATION_PREFIX.is_match(value)
            && let Some(operand) = operand
        {
            combined = format!("{value}{operand}");
            &combined
        } else {
            value
        };
        if let Some(parts) = DUPLICATION.captures(duplication)
            && state.fds.contains(&parts[2])
        {
            stdin_remote |= mark_descriptor(&parts[1], state, files);
        }
        if let Some(parts) = REDIRECTION.captures(value)
            && let Some(operand) = operand
            && matches!(&parts[2], "<" | "<<<" | "<>")
            && (results
                .iter()
                .any(|(marker, _, flow)| flow.output && operand.contains(*marker))
                || files.contains(&file_key(operand)))
        {
            stdin_remote |= mark_descriptor(&parts[1], state, files);
        }
    }
    stdin_remote
}

struct Stage<'a> {
    script: &'a Script<'a>,
    indices: &'a [usize],
    argv: &'a StageWords,
}

fn stage(
    Stage {
        script,
        indices,
        argv,
    }: Stage<'_>,
    captures: &Captures,
    state: &mut State,
    files: &mut Names,
    depth: usize,
    stdin_remote: bool,
) -> ScanResult<Flow> {
    let tokens = script.tokens(indices);
    let StageWords {
        head,
        values,
        protected,
        offset,
        words,
    } = argv;
    let name = words.first().map_or("", |word| shell_command_name(word));
    let mut remote = FETCHERS.contains(&name);
    let export_declaration = export_declaration(name, words);
    if export_declaration {
        state
            .exported
            .extend(declared_names(words).map(str::to_owned));
    }
    let mut command_variables = state.variables.clone();
    let mut command_exported = state.exported.clone();
    let mut results = Vec::new();
    for (marker, capture) in captures {
        if tokens
            .iter()
            .any(|token| token.value.contains(marker.as_str()))
        {
            let result = capture_result(capture, state, files, depth)?;
            if result.blocked {
                return Ok(Flow::BLOCKED);
            }
            results.push((marker.as_str(), capture, result));
        }
    }

    if read_remote_stdin(&tokens, &results, state, files) || stdin_remote {
        if !data_consumer(words) {
            return Ok(Flow::BLOCKED);
        }
        remote = true;
    }
    let arithmetic = name == "let"
        || (name == "[["
            && words
                .iter()
                .any(|word| NUMERIC_OPTIONS.contains(&word.as_str())))
        || head
            .iter()
            .map(|&index| &script.scan.tokens[index])
            .any(|token| {
                !token.quoted
                    && (token.value.starts_with("((")
                        || (token.value.starts_with("[[") && NUMERIC_TEST.is_match(&token.value))
                        || ARRAY_REFERENCE.is_match(&token.value))
            });
    if arithmetic && names_intersect(&values.join(" "), &state.variables) {
        return Ok(Flow::BLOCKED);
    }

    let declaration = declaration_data(words);
    for (index, value) in values.iter().enumerate() {
        if !script.scan.tokens[head[index]].quoted
            && let Some(body) = value
                .strip_prefix('(')
                .and_then(|body| body.strip_suffix(')'))
        {
            let flow = analyze(body, &mut state.clone(), files, depth + 1, false)?;
            if flow.blocked {
                return Ok(flow);
            }
            remote |= flow.output;
        }
        let assignment = ASSIGNMENT.captures(value);
        let before_command = (index as isize) < *offset;
        if let Some(assignment) = &assignment
            && matches!(&assignment[1], "BASH_ENV" | "ENV")
            && before_command
            && interpreter(words)
            && files.contains(&file_key(&value[assignment[0].len()..]))
        {
            return Ok(Flow::BLOCKED);
        }
        let assignment_data = assignment.is_some()
            && (declaration
                || (before_command
                    && (ASSIGNMENT.is_match(script.raw(head[index]))
                        || protected[..index]
                            .iter()
                            .any(|word| environment_wrapper(word)))));
        let token_remote = results.iter().any(|(marker, capture, flow)| {
            value.contains(*marker) && !capture.output_sink && flow.output
        });
        if token_remote {
            if let Some(assignment) = &assignment
                && (value[assignment[0].len()..].starts_with('(')
                    || state.restricted.contains(&assignment[1]))
            {
                return Ok(Flow::BLOCKED);
            }
            if !assignment_data && !data_argument(words, index as isize - *offset) {
                return Ok(Flow::BLOCKED);
            }
        }
        if let Some(assignment) = assignment.filter(|_| assignment_data) {
            if token_remote {
                let variable = &assignment[1];
                if words.is_empty() || declaration {
                    state.variables.insert(variable.to_owned());
                } else {
                    command_variables.insert(variable.to_owned());
                }
                if before_command || export_declaration {
                    command_exported.insert(variable.to_owned());
                }
                if !before_command && export_declaration {
                    state.exported.insert(variable.to_owned());
                }
            }
        } else if token_remote {
            remote = true;
            if name == "for"
                && let Some(variable) = words.get(1)
            {
                state.variables.insert(variable.clone());
            }
        }
    }

    // A conditional assignment never proves that previous remote output was erased.
    if !state.variables.is_disjoint(&state.restricted) {
        return Ok(Flow::BLOCKED);
    }
    let exposed: Names = command_exported
        .iter()
        .filter(|&name| state.variables.contains(name) || command_variables.contains(name))
        .cloned()
        .collect();
    if !exposed.is_empty()
        && !DECLARATIONS.contains(&name)
        && !data_consumer(words)
        && (interpreter(words) || names_intersect(&words.join(" "), &exposed))
    {
        return Ok(Flow::BLOCKED);
    }

    let input_file = tokens.windows(2).any(|pair| {
        !pair[0].quoted
            && pair[0]
                .value
                .trim_start_matches(|ch: char| ch.is_ascii_digit())
                == "<"
            && files.contains(&file_key(&pair[1].value))
    });
    for (index, value) in values.iter().enumerate() {
        if files.contains(&file_key(value)) {
            if !data_argument(words, index as isize - *offset) {
                return Ok(Flow::BLOCKED);
            }
            remote = true;
        }
    }
    if input_file {
        if !data_consumer(words) {
            return Ok(Flow::BLOCKED);
        }
        remote = true;
    }
    if remote {
        for (_, capture, _) in &results {
            if capture.output_sink
                && analyze(&capture.body, &mut state.clone(), files, depth + 1, true)?.blocked
            {
                return Ok(Flow::BLOCKED);
            }
        }
    }
    for nested in wrapper_scripts(std::slice::from_ref(protected), true) {
        let flow = if protected
            .iter()
            .take((offset + 2).max(1) as usize)
            .any(|word| word == "eval")
        {
            // eval assignments remain in the caller's scope.
            analyze(&nested, state, files, depth + 1, false)?
        } else {
            let mut child = state.clone();
            child.variables.clone_from(&command_variables);
            child.exported.clone_from(&command_exported);
            analyze(&nested, &mut child, files, depth + 1, false)?
        };
        if flow.blocked {
            return Ok(flow);
        }
        remote |= flow.output;
    }
    if remote {
        files.extend(output_files(&tokens, words));
    }
    Ok(Flow::output(
        remote && !DECLARATIONS.contains(&name) && name != "for",
    ))
}

fn heredoc_result(
    text: &str,
    quoted: bool,
    words: &[String],
    state: &State,
    files: &mut Names,
    depth: usize,
) -> ScanResult<Flow> {
    if !data_consumer(words) {
        return analyze(text, &mut state.clone(), files, depth + 1, false);
    }
    if quoted {
        return Ok(Flow::default());
    }
    let (_, captures) = capture_words(text, None)?;
    let mut remote = false;
    for (_, capture) in &captures {
        let flow = capture_result(capture, state, files, depth)?;
        if flow.blocked {
            return Ok(flow);
        }
        remote |= flow.output;
    }
    Ok(Flow::output(remote))
}

fn analyze(
    command: &str,
    state: &mut State,
    files: &mut Names,
    depth: usize,
    stdin_remote: bool,
) -> ScanResult<Flow> {
    check_input_length(command)?;
    if depth > SHELL_WRAPPER_DEPTH {
        return Ok(Flow {
            blocked: possible_fetch(command) || !state.variables.is_empty(),
            ..Flow::default()
        });
    }
    let (rendered, captures) = capture_words(command, None)?;
    let script = Script::new(&rendered)?;
    let segments: Vec<_> = script
        .segments()
        .into_iter()
        .map(|(first, last)| {
            script
                .pipeline(&(first..=last).collect::<Vec<_>>())
                .into_iter()
                .map(|indices| {
                    let argv = script.stage_words(&indices)?;
                    state
                        .restricted
                        .extend(restricted_names(&argv.words).map(str::to_owned));
                    Ok((indices, argv))
                })
                .collect::<ScanResult<Vec<_>>>()
        })
        .collect::<ScanResult<_>>()?;

    let mut remote_output = false;
    for segment in segments {
        let mut pipeline_remote = stdin_remote;
        for (indices, argv) in segment {
            let mut heredoc_remote = false;
            for body in script.heredocs(&indices) {
                let flow =
                    heredoc_result(&body.text, body.quoted, &argv.words, state, files, depth)?;
                if flow.blocked {
                    return Ok(flow);
                }
                heredoc_remote |= flow.output;
            }
            let flow = stage(
                Stage {
                    script: &script,
                    indices: &indices,
                    argv: &argv,
                },
                &captures,
                state,
                files,
                depth,
                pipeline_remote || heredoc_remote,
            )?;
            if flow.blocked {
                return Ok(flow);
            }
            pipeline_remote |= flow.output || heredoc_remote;
            if pipeline_remote {
                files.extend(output_files(&script.tokens(&indices), &argv.words));
            }
        }
        remote_output |= pipeline_remote;
    }
    for nested in shell_input_scripts(&rendered, Reading::Python)? {
        let flow = analyze(&nested, &mut state.clone(), files, depth + 1, false)?;
        if flow.blocked {
            return Ok(flow);
        }
        remote_output |= flow.output;
    }
    Ok(Flow::output(remote_output))
}
