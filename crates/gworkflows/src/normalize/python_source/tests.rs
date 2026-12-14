use std::thread;

use ruff_python_parser::{Mode, ParseOptions, parse_unchecked};

use super::{
    DepthLimit, PythonSourceError, UnsupportedSyntaxErrorKind, parse_expression, parse_module,
};

// The drop glue of a 6000-level tree needs far more stack than this, so a pass shows the
// release ran iteratively.
const SMALL_STACK: usize = 128 * 1024;

fn ruff_messages(source: &str, mode: Mode) -> Vec<String> {
    parse_unchecked(source, ParseOptions::from(mode))
        .errors()
        .iter()
        .map(|error| error.error.to_string())
        .collect()
}

#[test]
fn no_parser_message_reaches_the_error() {
    // The parser's identifier error and the three lexer free-text errors.
    for (source, reason) in [
        ("def (:", "OtherError"),
        ("0x", "LexicalOtherError"),
        ("1._", "LexicalOtherError"),
        ("0123", "LexicalOtherError"),
    ] {
        let messages = ruff_messages(source, Mode::Module);
        assert!(!messages.is_empty(), "{source:?} must fail in Ruff");
        let error = parse_module(source).expect_err("syntax error");
        assert_eq!(error, PythonSourceError::Syntax { reason }, "{source:?}");
        let shown = format!("{error:?}");
        for message in &messages {
            assert!(
                !shown.contains(message.as_str()),
                "{source:?} leaked {message:?}"
            );
        }
        assert!(!shown.contains(source), "{source:?} leaked its source");
    }
}

#[test]
fn version_errors_are_refused_at_the_python_314_target() {
    // Python 3.15 syntax: Ruff reports it only in the version list, which `into_result` ignores.
    assert_eq!(
        parse_module("lazy import os\n").map(drop),
        Err(PythonSourceError::UnsupportedSyntax {
            kind: UnsupportedSyntaxErrorKind::LazyImportStatement
        })
    );
    // Ruff's default target is 3.11, which would refuse this 3.14 template string.
    assert!(parse_module("t\"x\"\n").is_ok());
}

#[test]
fn tokenizer_limits_match_cpython() {
    let nested = |depth: usize| format!("{}1{}", "(".repeat(depth), ")".repeat(depth));
    assert!(parse_expression(&nested(200)).is_ok());
    assert_eq!(
        parse_expression(&nested(201)).map(drop),
        Err(PythonSourceError::Depth {
            limit: DepthLimit::Brackets
        })
    );
    // A replacement field's brace counts as an open bracket.
    let field = |depth: usize| format!("f\"{{{}}}\"", nested(depth));
    assert!(parse_expression(&field(199)).is_ok());
    assert_eq!(
        parse_expression(&field(200)).map(drop),
        Err(PythonSourceError::Depth {
            limit: DepthLimit::Brackets
        })
    );

    let indented = |levels: usize| {
        let mut source: String = (0..levels)
            .map(|level| format!("{}if x:\n", " ".repeat(level)))
            .collect();
        source.push_str(&" ".repeat(levels));
        source.push_str("pass\n");
        source
    };
    assert!(parse_module(&indented(99)).is_ok());
    assert_eq!(
        parse_module(&indented(100)).map(drop),
        Err(PythonSourceError::Depth {
            limit: DepthLimit::Indentation
        })
    );

    let strings = |depth: usize| {
        let mut source = "1".to_owned();
        for _ in 0..depth {
            source = format!("f\"{{{source}}}\"");
        }
        source
    };
    assert!(parse_expression(&strings(149)).is_ok());
    assert_eq!(
        parse_expression(&strings(150)).map(drop),
        Err(PythonSourceError::Depth {
            limit: DepthLimit::InterpolatedStrings
        })
    );

    assert!(parse_expression("f\"{x:{y:{z}}}\"").is_ok());
    assert_eq!(
        parse_expression("f\"{x:{y:{z:{w}}}}\"").map(drop),
        Err(PythonSourceError::Depth {
            limit: DepthLimit::FormatSpec
        })
    );
    // Braces of a dict inside a field are brackets, and they open no format spec.
    assert!(parse_expression("f\"{ {1: {2: {3: {4: 5}}}} }\"").is_ok());
}

#[test]
fn atom_parentheses_add_no_chain_link() {
    let terms = vec!["(a)"; 4000].join(" + ");
    assert!(parse_expression(&terms).is_ok());
}

#[test]
fn deep_trees_release_on_a_small_stack() {
    let chain = format!("1{}", "+1".repeat(6000));
    let module = parse_module(&chain).expect("6000 links parse");
    let expression = parse_expression(&format!("{}1", "-".repeat(6000))).expect("6000 links parse");
    thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(move || drop((module, expression)))
        .expect("spawn release thread")
        .join()
        .expect("release finished on a small stack");
}

#[test]
fn rejected_deep_trees_release_on_a_small_stack() {
    // Ruff recovers a 6000-level tree before reporting the trailing error.
    let source = format!("f{}(", "()".repeat(5999));
    let refused = thread::Builder::new()
        .stack_size(4 * SMALL_STACK)
        .spawn(move || parse_module(&source).map(drop))
        .expect("spawn parse thread")
        .join()
        .expect("rejected tree released on a small stack");
    assert!(
        matches!(refused, Err(PythonSourceError::Syntax { .. })),
        "{refused:?}"
    );
}
