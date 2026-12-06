use std::borrow::Cow;
use std::collections::HashSet;

use tree_sitter::{Node, Parser};
use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfkc_quick};

use super::{Finding, LocatedFinding, ScanError, Severity};

pub(super) fn scan<'a>(
    path: &'a str,
    text: &str,
    findings: &mut Vec<LocatedFinding<'a>>,
    suppressed: &mut HashSet<&'static str>,
) -> Result<(), ScanError> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|_| ScanError::Unavailable)?;
    let tree = parser.parse(text, None).ok_or(ScanError::Unavailable)?;
    if tree.root_node().has_error() {
        return Ok(());
    }

    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        if node.kind() == "call"
            && let Some(rule) = classify_call(node, text)
        {
            let line = node.start_position().row + 1;
            suppressed.insert(rule.id);
            findings.push((
                path,
                line,
                Finding {
                    severity: rule.severity,
                    title: rule.id.to_owned(),
                    description: rule.explanation.into_owned(),
                    category: rule.category.to_owned(),
                    remediation: "Avoid this pattern in extension code.".to_owned(),
                    location: format!("{path}:{line}"),
                },
            ));
        }

        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return Ok(());
            }
        }
    }
}

struct CallFinding {
    id: &'static str,
    severity: Severity,
    explanation: Cow<'static, str>,
    category: &'static str,
}

fn classify_call(call: Node<'_>, text: &str) -> Option<CallFinding> {
    let function = unwrap_parentheses(call.child_by_field_name("function")?)?;
    let (id, severity, explanation) = match function.kind() {
        "identifier" => match identifier(function, text)?.as_ref() {
            "eval" => (
                "PY_EVAL",
                Severity::Medium,
                "eval() executes arbitrary expressions at runtime.",
            ),
            "exec" => (
                "PY_EXEC",
                Severity::Medium,
                "exec() executes arbitrary code at runtime.",
            ),
            "compile" => (
                "PY_COMPILE",
                Severity::Medium,
                "compile() can prepare arbitrary code for execution.",
            ),
            _ => return None,
        },
        "attribute" => {
            let object = unwrap_parentheses(function.child_by_field_name("object")?)?;
            let module = identifier(object, text)?;
            let attribute = identifier(function.child_by_field_name("attribute")?, text)?;
            match (module.as_ref(), attribute.as_ref()) {
                ("os", "system") => (
                    "PY_OS_SYSTEM",
                    Severity::High,
                    "os.system() executes shell commands.",
                ),
                ("os", "popen") => (
                    "PY_OS_POPEN",
                    Severity::High,
                    "os.popen() executes shell commands.",
                ),
                ("subprocess", "run" | "call" | "Popen" | "check_call" | "check_output")
                    if has_shell_true(call, text) =>
                {
                    return Some(CallFinding {
                        id: "MED_SUBPROCESS_SHELL",
                        severity: Severity::Medium,
                        explanation: Cow::Owned(format!(
                            "subprocess.{attribute}(shell=True) executes commands via the shell."
                        )),
                        category: "execution_abuse",
                    });
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(CallFinding {
        id,
        severity,
        explanation: Cow::Borrowed(explanation),
        category: "security",
    })
}

fn has_shell_true(call: Node<'_>, text: &str) -> bool {
    let Some(arguments) = call.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = arguments.walk();
    arguments.named_children(&mut cursor).any(|argument| {
        argument.kind() == "keyword_argument"
            && argument
                .child_by_field_name("name")
                .and_then(|node| identifier(node, text))
                .is_some_and(|name| name == "shell")
            && argument
                .child_by_field_name("value")
                .and_then(unwrap_parentheses)
                .is_some_and(|value| value.kind() == "true")
    })
}

fn unwrap_parentheses(mut node: Node<'_>) -> Option<Node<'_>> {
    while node.kind() == "parenthesized_expression" {
        let mut cursor = node.walk();
        node = node
            .named_children(&mut cursor)
            .find(|child| !child.is_extra())?;
    }
    Some(node)
}

fn identifier<'a>(node: Node<'_>, text: &'a str) -> Option<Cow<'a, str>> {
    if node.kind() != "identifier" {
        return None;
    }
    let raw = text.get(node.byte_range())?;
    Some(if is_nfkc_quick(raw.chars()) == IsNormalized::Yes {
        Cow::Borrowed(raw)
    } else {
        Cow::Owned(raw.nfkc().collect())
    })
}
