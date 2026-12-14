use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;

use gobby_core::admission::py_strip;
use regex::{Match, Regex};
use serde_json::{Map, Value};

use super::cell_shell_reach::static_code;
use super::literal_shell_calls::{
    literal_exec_calls, literal_shell_calls, py_word, repeated_spans,
};

macro_rules! pattern {
    ($name:ident, $pattern:literal) => {
        static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect("valid Codex shell evidence pattern"));
    };
}

pattern!(EXEC_CALL, r"\btools\.exec_command[\s\x1c-\x1f]*\(");
pattern!(
    CONCURRENT,
    r"\bPromise\.(?:all|allSettled|race|any)[\s\x1c-\x1f]*\("
);
pattern!(
    EXEC_LITERAL,
    r#"(?s)(?:\A|[{,])[\s\x1c-\x1f]*(?:cmd|"cmd")[\s\x1c-\x1f]*:[\s\x1c-\x1f]*("(?:\\.|[^"\\])*")"#
);
pattern!(
    EXEC_RESULT,
    r"\btools\.(?:exec_command|write_stdin)[\s\x1c-\x1f]*\("
);
pattern!(
    AWAITED,
    r"\Aawait[\s\x1c-\x1f]+tools\.[$\p{L}\p{N}_]+[\s\x1c-\x1f]*\("
);
pattern!(
    BINDING,
    r"\b(?:const|let|var)[\s\x1c-\x1f]+(?P<name>[$A-Z_a-z][$\p{L}\p{N}_]*)[\s\x1c-\x1f]*=[\s\x1c-\x1f]*await[\s\x1c-\x1f]+tools\.[$\p{L}\p{N}_]+[\s\x1c-\x1f]*\("
);
pattern!(OUTPUT, r"(?:text|console\.[$\p{L}\p{N}_]+)[\s\x1c-\x1f]*\(");
pattern!(STRINGIFY, r"\AJSON\.stringify[\s\x1c-\x1f]*\(");
pattern!(WRITE_STDIN, r"\btools\.write_stdin[\s\x1c-\x1f]*\(");
pattern!(
    STDIN_ARGS,
    r#"(?s)\btools\.write_stdin[\s\x1c-\x1f]*\([\s\x1c-\x1f]*\{((?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^}"'])*)\}[\s\x1c-\x1f]*\)"#
);
pattern!(
    STDIN_SESSION,
    r#"\bsession_id[\s\x1c-\x1f]*:[\s\x1c-\x1f]*("(?:\\.|[^"\\])*"|-?\d+)"#
);
pattern!(
    STDIN_CHARS,
    r#"(?s)(?:\A|[{,])[\s\x1c-\x1f]*(?:chars|"chars")[\s\x1c-\x1f]*:[\s\x1c-\x1f]*("(?:\\.|[^"\\])*")"#
);

pub(super) fn contains_exec_call(source: &str) -> bool {
    EXEC_CALL.is_match(source)
}

pub(crate) fn functions_command(arguments: &Value) -> Option<String> {
    if let Some(input) = arguments.as_object() {
        return command(input).map(str::to_owned);
    }
    let source = arguments.as_str()?;
    let code = static_code(source)?;
    let mut calls = EXEC_CALL.find_iter(&code);
    let call = calls.next()?;
    if calls.next().is_some()
        || source.contains("${")
        || CONCURRENT.is_match(&code)
        || repeated_spans(&code)?
            .iter()
            .any(|range| range.contains(&call.start()))
    {
        return None;
    }
    let (body, _) = call_argument(source, call.end() - 1)?;
    let literal: Value = extract_literal(&EXEC_LITERAL, body)?;
    literal
        .as_str()
        .filter(|command| !command.is_empty())
        .map(str::to_owned)
}

pub(super) fn functions_workdir(arguments: &Value) -> Option<String> {
    let source = arguments.as_str()?;
    let calls = literal_exec_calls(source)?;
    let [call] = calls.as_slice() else {
        return None;
    };
    workdir(call)
}

/// Explains why a `functions.exec` wrapper cannot supply literal shell provenance
/// (Python `execution_chain.py:181-206`). The text is the hook's block reason.
pub fn validate_functions_exec_wrapper(arguments: &Value) -> Option<String> {
    let mut arguments = arguments;
    while let Some(inner) = arguments
        .as_object()
        .and_then(|input| input.get("arguments"))
    {
        arguments = inner;
    }
    let source = arguments.as_str()?;
    // Ambiguous syntax counts every raw occurrence, so a hidden call still refuses.
    let code = static_code(source);
    let call_count = EXEC_CALL
        .find_iter(code.as_deref().unwrap_or(source))
        .count();
    if call_count == 0 {
        return None;
    }
    if call_count > 1 {
        return literal_shell_calls(arguments).is_none().then(|| {
            "functions.exec shell wrappers may contain exactly one static exec_command call; \
             run batched validations as separate native commands"
                .to_owned()
        });
    }
    if functions_command(arguments).is_none() {
        return Some(
            "functions.exec shell wrapper command must be one statically attributable literal \
             exec_command call"
                .to_owned(),
        );
    }
    let literal_object = single_literal_call(arguments).filter(|fields| {
        fields
            .get("workdir")
            .is_none_or(|value| literal_workdir(value).is_some())
    });
    literal_object.is_none().then(|| {
        "functions.exec shell wrapper arguments must be one statically attributable literal object"
            .to_owned()
    })
}

/// Normalizes one proven literal shell call for native and managed before hooks
/// (Python `execution_chain.py:243-256`).
pub fn functions_exec_shell_input(arguments: &Value) -> Option<Map<String, Value>> {
    let arguments = match arguments.as_object() {
        Some(input) => input.get("arguments")?,
        None => arguments,
    };
    if validate_functions_exec_wrapper(arguments).is_some() {
        return None;
    }
    let command = functions_command(arguments)?;
    let workdir = match arguments.as_object() {
        Some(fields) => fields.get("workdir").and_then(literal_workdir),
        None => single_literal_call(arguments)
            .and_then(|fields| fields.get("workdir").and_then(literal_workdir)),
    };
    let mut input = Map::new();
    input.insert("command".to_owned(), command.into());
    if let Some(workdir) = workdir {
        input.insert("workdir".to_owned(), workdir.into());
    }
    Some(input)
}

fn single_literal_call(arguments: &Value) -> Option<Map<String, Value>> {
    let mut calls = literal_shell_calls(arguments)?;
    (calls.len() == 1).then(|| calls.remove(0))
}

fn literal_workdir(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|path| !py_strip(path).is_empty())
        .map(str::to_owned)
}

pub(super) fn command(input: &Map<String, Value>) -> Option<&str> {
    input
        .get("cmd")?
        .as_str()
        .filter(|command| !command.is_empty())
}

pub(super) fn workdir(input: &Map<String, Value>) -> Option<String> {
    let cwd = input.get("workdir")?.as_str()?;
    Path::new(cwd).is_absolute().then(|| cwd.into())
}

pub(super) fn object_arguments(value: &Value) -> Option<Cow<'_, Map<String, Value>>> {
    match value {
        Value::Object(object) => Some(Cow::Borrowed(object)),
        Value::String(source) => serde_json::from_str(source).ok().map(Cow::Owned),
        _ => None,
    }
}

pub(super) fn session_id(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) if value.is_i64() || value.is_u64() => Some(value.to_string()),
        _ => None,
    }
}

pub(super) fn functions_session(value: &Value) -> Option<String> {
    if let Some(object) = value.as_object() {
        return session_id(object.get("session_id")?);
    }
    let body = nested_stdin_args(value.as_str()?)?;
    session_id(&extract_literal(&STDIN_SESSION, body)?)
}

pub(super) fn functions_typed(value: &Value) -> Option<String> {
    let body = nested_stdin_args(value.as_str()?)?;
    let value = extract_literal(&STDIN_CHARS, body)?;
    typed(&value)
}

pub(super) fn typed(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(py_strip)
        .filter(|chars| !chars.is_empty())
        .map(str::to_owned)
}

fn nested_stdin_args(source: &str) -> Option<&str> {
    if WRITE_STDIN.find_iter(source).count() != 1 {
        return None;
    }
    Some(STDIN_ARGS.captures(source)?.get(1)?.as_str())
}

fn extract_literal(pattern: &Regex, body: &str) -> Option<Value> {
    let mut fields = pattern.captures_iter(body);
    let capture = fields.next()?.get(1)?.as_str();
    if fields.next().is_some() {
        return None;
    }
    serde_json::from_str(capture).ok()
}

pub(super) fn prints_whole_tool_results(value: &Value) -> bool {
    let Some(source) = value.as_str() else {
        return false;
    };
    if EXEC_RESULT.find_iter(source).count() != 1 {
        return false;
    }
    let mut bindings = HashSet::new();
    if BINDING
        .captures_iter(source)
        .filter_map(|capture| capture.name("name"))
        .any(|name| !bindings.insert(name.as_str()))
    {
        return false;
    }
    let mut outputs = output_calls(source).peekable();
    outputs.peek().is_some() && outputs.all(|output| prints_whole_result(source, output, &bindings))
}

fn output_calls(source: &str) -> impl Iterator<Item = Match<'_>> {
    let mut cursor = 0;
    std::iter::from_fn(move || {
        while let Some(output) = OUTPUT.find_at(source, cursor) {
            if source[..output.start()]
                .chars()
                .next_back()
                .is_some_and(|character| matches!(character, '$' | '.') || py_word(character))
            {
                cursor = output.start() + source[output.start()..].chars().next()?.len_utf8();
                continue;
            }
            cursor = output.end();
            return Some(output);
        }
        None
    })
}

fn prints_whole_result(source: &str, output: Match<'_>, bindings: &HashSet<&str>) -> bool {
    if !output.as_str().starts_with("text") {
        return false;
    }
    let Some((argument, _)) = call_argument(source, output.end() - 1) else {
        return false;
    };
    let mut expression = py_strip(argument);
    if let Some(stringify) = STRINGIFY.find(expression) {
        let Some((inner, end)) = call_argument(expression, stringify.end() - 1) else {
            return false;
        };
        if !py_strip(&expression[end..]).is_empty() {
            return false;
        }
        expression = py_strip(inner);
    }
    if let Some(awaited) = AWAITED.find(expression) {
        return call_argument(expression, awaited.end() - 1)
            .is_some_and(|(_, end)| py_strip(&expression[end..]).is_empty());
    }
    bindings.contains(expression)
}

fn call_argument(source: &str, open: usize) -> Option<(&str, usize)> {
    let mut depth = 0;
    let mut quote = None;
    let mut chars = source[open..].char_indices();
    while let Some((offset, character)) = chars.next() {
        if let Some(end) = quote {
            if character == '\\' {
                chars.next()?;
            } else if character == end {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' | '`' => quote = Some(character),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&source[open + 1..open + offset], open + offset + 1));
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exec_call_pattern() {
        assert!(contains_exec_call("tools.exec_command\u{85}("));
        assert!(!contains_exec_call("λtools.exec_command("));
    }

    #[test]
    fn concurrent_pattern() {
        assert!(CONCURRENT.is_match("Promise.allSettled\u{85}("));
        assert!(!CONCURRENT.is_match("Promise.allExtra("));
    }

    #[test]
    fn command_literal_pattern() {
        assert_eq!(
            extract_literal(&EXEC_LITERAL, "{\ncmd:\u{85}\"β\"}"),
            Some(json!("β"))
        );
        assert!(extract_literal(&EXEC_LITERAL, "{cmd:dynamic()}").is_none());
    }

    #[test]
    fn execution_result_pattern() {
        assert_eq!(
            EXEC_RESULT
                .find_iter("tools.exec_command(\ntools.write_stdin(")
                .count(),
            2
        );
        assert!(!EXEC_RESULT.is_match("tools.write_stdin_extra("));
    }

    #[test]
    fn awaited_pattern() {
        assert!(AWAITED.is_match("await\u{85}tools.$é("));
        assert!(!AWAITED.is_match("other(await tools.x("));
    }

    #[test]
    fn result_binding_pattern() {
        assert_eq!(
            BINDING
                .captures("const aλ = await tools.exec_command(")
                .and_then(|capture| capture.name("name"))
                .map(|name| name.as_str()),
            Some("aλ")
        );
        assert!(!BINDING.is_match("const a = tools.exec_command("));
    }

    #[test]
    fn output_call_previous_character() {
        assert_eq!(
            output_calls("λtext(1); $console.log(2); console.β(3); text\n(4)")
                .map(|matched| matched.as_str())
                .collect::<Vec<_>>(),
            ["console.β(", "text\n("]
        );
        assert_eq!(output_calls("prefix.console.text(1)").count(), 0);
    }

    #[test]
    fn stringify_pattern() {
        assert!(STRINGIFY.is_match("JSON.stringify\u{85}("));
        assert!(!STRINGIFY.is_match("other.JSON.stringify("));
    }

    #[test]
    fn stdin_call_pattern() {
        assert!(WRITE_STDIN.is_match("tools.write_stdin\n("));
        assert!(!WRITE_STDIN.is_match("xtools.write_stdin("));
    }

    #[test]
    fn stdin_arguments_pattern() {
        assert_eq!(
            nested_stdin_args("tools.write_stdin({chars:\"λ}\"})"),
            Some("chars:\"λ}\"")
        );
        assert!(nested_stdin_args("tools.write_stdin({chars:\"x\"}").is_none());
    }

    #[test]
    fn stdin_session_pattern() {
        assert_eq!(
            functions_session(&json!("tools.write_stdin({session_id:\u{85}\"λ\"})")).as_deref(),
            Some("λ")
        );
        assert!(functions_session(&json!("tools.write_stdin({session_id:session})")).is_none());
    }

    #[test]
    fn stdin_chars_pattern() {
        assert_eq!(
            functions_typed(&json!("tools.write_stdin({chars:\u{85}\"λ\\n\"})")).as_deref(),
            Some("λ")
        );
        assert!(functions_typed(&json!("tools.write_stdin({nochars:\"λ\"})")).is_none());
    }
}
