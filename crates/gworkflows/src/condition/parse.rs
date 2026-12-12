//! Normalization, parse dispositions and the iterative subset check.
//!
//! Python oracle: `safe_evaluator.py:107-150` (normalize, parse) and
//! `expression_validation.py:12-49` (subset). Trees can nest thousands of levels, so every walk
//! here keeps an explicit stack.

use ruff_python_ast::token::{TokenFlags, TokenKind};
use ruff_python_parser::{Mode, lexer};

use super::value::is_space;
use super::{Cause, ConditionError, ParseCause, Parser, Vocabulary, deterministic};
use crate::normalize::python_source::ast::{self, Expr};
use crate::normalize::python_source::{ExpressionAst, PythonSourceError};

/// Builtins a condition may call or name (`safe_evaluator.py:436-446`), unless its vocabulary
/// is exact (see `Vocabulary::with_builtins`).
pub(super) const BUILTINS: [&str; 9] = [
    "len",
    "bool",
    "str",
    "int",
    "list",
    "dict",
    "any",
    "all",
    "isinstance",
];

/// The union of `SafeExpressionEvaluator.SAFE_METHODS` (`safe_evaluator.py:270-285`).
pub(super) const METHODS: [&str; 16] = [
    "get",
    "keys",
    "values",
    "items",
    "strip",
    "lstrip",
    "rstrip",
    "startswith",
    "endswith",
    "lower",
    "upper",
    "split",
    "partition",
    "rpartition",
    "count",
    "index",
];

/// Collapse whitespace outside string literals, as `_normalize_expr` does.
///
/// A tokenizer error that Python's `tokenize` reports as `TokenError` (an unterminated string, a
/// bad line continuation, or unbalanced brackets) falls back to `" ".join(source.split())`. An
/// indentation error escapes as a syntax refusal, as `IndentationError` and `TabError` do.
pub fn normalize(source: &str) -> Result<String, ConditionError> {
    scan(source).map(|scanned| scanned.text)
}

/// The normalized text, and whether a string literal holds a lone-surrogate escape. Ruff cooks
/// `'\ud800'` to U+FFFD, a different value from Python's, so such a condition never evaluates.
struct Scanned {
    text: String,
    surrogate: bool,
    /// Python's `tokenize` raised `TokenError`; `text` is the whitespace-joined fallback.
    token_error: bool,
}

fn scan(source: &str) -> Result<Scanned, ConditionError> {
    let joined = |source: &str| {
        Ok(Scanned {
            text: join(source),
            surrogate: false,
            token_error: true,
        })
    };
    let mut spans = Vec::new();
    let mut surrogate = false;
    let mut open = 0_usize;
    let mut indents = vec![(0_u32, 0_u32)];
    let mut line_start = true;
    let mut lexer = lexer::lex(source, Mode::Module);
    loop {
        let token = lexer.next_token();
        let range = lexer.current_range();
        let text = &source[range.start().to_usize()..range.end().to_usize()];
        let trivia = matches!(
            token,
            TokenKind::Comment
                | TokenKind::NonLogicalNewline
                | TokenKind::Indent
                | TokenKind::Dedent
        ) || (token == TokenKind::Unknown
            && text.chars().all(|c| matches!(c, ' ' | '\t' | '\x0c')));
        if line_start && !trivia && token != TokenKind::EndOfFile {
            line_start = false;
            if !indentation_consistent(source, range.start().to_usize(), &mut indents) {
                return Err(deterministic(
                    Cause::Parse(ParseCause::Syntax),
                    "inconsistent indentation",
                ));
            }
        }
        match token {
            TokenKind::EndOfFile => break,
            TokenKind::Newline => line_start = true,
            TokenKind::String
                if lexer
                    .current_flags()
                    .intersects(TokenFlags::UNCLOSED_STRING) =>
            {
                return joined(source);
            }
            TokenKind::String => {
                let flags = lexer.current_flags();
                surrogate |= !flags.intersects(TokenFlags::BYTE_STRING | TokenFlags::RAW_STRING)
                    && has_surrogate_escape(text);
                spans.push((range.start().to_usize(), range.end().to_usize()));
            }
            // Python's tokenizer reports `TokenError` for brackets or formatted strings still
            // open at the end. A mismatched or extra closer is not one: `(]` and `)` collapse
            // normally (measure-green3-python.md).
            TokenKind::Lpar
            | TokenKind::Lsqb
            | TokenKind::Lbrace
            | TokenKind::FStringStart
            | TokenKind::TStringStart => open += 1,
            TokenKind::Rpar
            | TokenKind::Rsqb
            | TokenKind::Rbrace
            | TokenKind::FStringEnd
            | TokenKind::TStringEnd => open = open.saturating_sub(1),
            // Ruff reports its own indentation errors over the line's whitespace, measuring a tab
            // as two columns; `indentation_consistent` applies CPython's rule instead. The same
            // shape at the end of input is Ruff's unexpected-EOF error, which Python reports as
            // `TokenError`.
            TokenKind::Unknown if trivia => {
                if source[range.end().to_usize()..].chars().all(is_space) {
                    return joined(source);
                }
            }
            TokenKind::Unknown if is_token_error(text) => return joined(source),
            _ => {}
        }
    }
    if open > 0 {
        return joined(source);
    }
    let mut normalized = String::with_capacity(source.len());
    let mut cursor = 0;
    for (start, end) in spans {
        collapse(&source[cursor..start], &mut normalized);
        normalized.push_str(&source[start..end]);
        cursor = end;
    }
    collapse(&source[cursor..], &mut normalized);
    Ok(Scanned {
        text: normalized.trim_matches(is_space).to_owned(),
        surrogate,
        token_error: false,
    })
}

/// CPython's tokenizer check for the logical line whose first token starts at `start`: the
/// indentation measured twice, a tab to the next multiple of 8 and a tab as 1, must order the
/// same way against the indent stack both times (`IndentationError` or `TabError` otherwise).
fn indentation_consistent(source: &str, start: usize, indents: &mut Vec<(u32, u32)>) -> bool {
    let line = source[..start]
        .rfind(['\n', '\r'])
        .map_or(0, |index| index + 1);
    let (mut column, mut alternate) = (0_u32, 0_u32);
    for character in source[line..start].chars() {
        match character {
            ' ' => (column, alternate) = (column + 1, alternate + 1),
            '\t' => (column, alternate) = ((column / 8 + 1) * 8, alternate + 1),
            '\x0c' => (column, alternate) = (0, 0),
            // A backslash continuation inside the indentation: not measured here.
            _ => return true,
        }
    }
    let &(top, top_alternate) = indents.last().expect("the stack keeps its root");
    if column > top {
        indents.push((column, alternate));
        return alternate > top_alternate;
    }
    while indents.len() > 1 && column < indents.last().expect("non-empty").0 {
        indents.pop();
    }
    let &(level, level_alternate) = indents.last().expect("the stack keeps its root");
    column == level && alternate == level_alternate
}

/// Whether a non-raw text literal's source holds a `\u` or `\U` escape of a UTF-16 surrogate.
fn has_surrogate_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'\\' {
            index += 1;
            continue;
        }
        let digits = match bytes.get(index + 1) {
            Some(b'u') => 4,
            Some(b'U') => 8,
            _ => {
                index += 2;
                continue;
            }
        };
        let value = text
            .get(index + 2..index + 2 + digits)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok());
        if value.is_some_and(|value| (0xD800..=0xDFFF).contains(&value)) {
            return true;
        }
        index += 2;
    }
    false
}

/// An error token Python's tokenizer turns into `TokenError`: an unterminated string (optional
/// prefix letters, then a quote) or a backslash continuation.
fn is_token_error(text: &str) -> bool {
    let body = text.trim_start_matches(|c: char| c.is_ascii_alphabetic());
    body.starts_with(['\'', '"']) || text.starts_with('\\')
}

fn join(source: &str) -> String {
    source
        .split(is_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `re.sub(r"\s+", " ", piece)`.
fn collapse(piece: &str, out: &mut String) {
    let mut in_space = false;
    for character in piece.chars() {
        if is_space(character) {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(character);
            in_space = false;
        }
    }
}

/// Normalize, then parse with `parser`. Every parser refusal is deterministic. The flag says a
/// string literal holds a lone-surrogate escape (see `Scanned`).
pub(super) fn parse(
    source: &str,
    parser: Parser<'_>,
) -> Result<(ExpressionAst, bool), ConditionError> {
    let scanned = scan(source)?;
    Ok((parse_scanned(&scanned.text, parser)?, scanned.surrogate))
}

/// What `regex_validation._condition_regexes` parses: no whitespace fallback, so a tokenizer
/// error is its own outcome. `Ok(None)` is Python's `TokenError`; the flag is the
/// lone-surrogate flag of [`parse`].
pub(crate) fn parse_tokenized(
    source: &str,
    parser: Parser<'_>,
) -> Result<Option<(ExpressionAst, bool)>, ConditionError> {
    let scanned = scan(source)?;
    if scanned.token_error {
        return Ok(None);
    }
    Ok(Some((
        parse_scanned(&scanned.text, parser)?,
        scanned.surrogate,
    )))
}

fn parse_scanned(text: &str, parser: Parser<'_>) -> Result<ExpressionAst, ConditionError> {
    parser(text).map_err(|error| {
        let (cause, reason) = match error {
            PythonSourceError::Syntax { .. } => (ParseCause::Syntax, "invalid syntax"),
            PythonSourceError::UnsupportedSyntax { .. } => {
                (ParseCause::Unsupported, "syntax outside Python 3.14")
            }
            PythonSourceError::OpaqueParserFailure => (ParseCause::Opaque, "parser failure"),
            PythonSourceError::Depth { .. } => (ParseCause::Depth, "too many nested brackets"),
            PythonSourceError::Resource => (ParseCause::Resource, "parser allocation failed"),
        };
        deterministic(Cause::Parse(cause), reason)
    })
}

/// CPython's default `sys.get_int_max_str_digits()`: a decimal literal with more digits is a
/// `SyntaxError`. Power-of-two bases are exempt.
const MAX_STR_DIGITS: usize = 4300;

/// The digit count of a decimal integer literal, or zero for a small or radix-prefixed one.
/// Ruff keeps an over-u64 literal's text: a radix literal whole, a decimal one without
/// underscores (ruff_python_parser parser/mod.rs:448-454).
fn decimal_digits(int: &ast::Int) -> usize {
    if int.as_u64().is_some() {
        return 0;
    }
    let text = int.to_string();
    let radix =
        text.len() > 1 && text.as_bytes()[0] == b'0' && text.as_bytes()[1].is_ascii_alphabetic();
    if radix { 0 } else { text.len() }
}

fn refuse(reason: &'static str) -> ConditionError {
    deterministic(Cause::Subset, reason)
}

/// Check every node against the subset without evaluating anything, and return the deepest
/// nesting in parent-to-child edges.
pub(super) fn admit<'t, V: Vocabulary + ?Sized>(
    root: &'t Expr,
    functions: &V,
) -> Result<u32, ConditionError> {
    let mut deepest = 0;
    let mut stack = vec![(root, 0_u32)];
    while let Some((expr, depth)) = stack.pop() {
        deepest = deepest.max(depth);
        let child = depth + 1;
        let mut push = |node: &'t Expr| stack.push((node, child));
        match expr {
            Expr::BoolOp(node) => node.values.iter().for_each(&mut push),
            Expr::Compare(node) => node.operands.iter().for_each(&mut push),
            Expr::UnaryOp(node) => {
                if node.op == ast::UnaryOp::Invert {
                    return Err(refuse("unsupported unary operator"));
                }
                push(&node.operand);
            }
            Expr::BinOp(node) => {
                if !matches!(
                    node.op,
                    ast::Operator::Add
                        | ast::Operator::Sub
                        | ast::Operator::FloorDiv
                        | ast::Operator::Mod
                ) {
                    return Err(refuse("unsupported binary operator"));
                }
                push(&node.left);
                push(&node.right);
            }
            Expr::NumberLiteral(node) => {
                if let ast::Number::Int(int) = &node.value
                    && decimal_digits(int) > MAX_STR_DIGITS
                {
                    return Err(deterministic(
                        Cause::Parse(ParseCause::Syntax),
                        "integer literal exceeds the decimal digit limit",
                    ));
                }
            }
            Expr::Name(_)
            | Expr::StringLiteral(_)
            | Expr::BytesLiteral(_)
            | Expr::BooleanLiteral(_)
            | Expr::NoneLiteral(_)
            | Expr::EllipsisLiteral(_) => {}
            Expr::Call(node) => {
                if node.arguments.keywords.iter().any(|kw| kw.arg.is_none()) {
                    return Err(refuse("unsupported keyword unpacking"));
                }
                match &*node.func {
                    Expr::Name(name) => {
                        let name = name.id.as_str();
                        let builtin = functions.with_builtins() && BUILTINS.contains(&name);
                        if !builtin && !functions.admits(name) {
                            return Err(refuse("function not allowed"));
                        }
                    }
                    Expr::Attribute(attribute) => {
                        if !METHODS.contains(&attribute.attr.as_str()) {
                            return Err(refuse("unsupported method call"));
                        }
                    }
                    _ => return Err(refuse("unsupported call type")),
                }
                push(&node.func);
                node.arguments.args.iter().for_each(&mut push);
                node.arguments
                    .keywords
                    .iter()
                    .for_each(|kw| push(&kw.value));
            }
            Expr::Attribute(node) => {
                if node.attr.as_str().starts_with("__") {
                    return Err(refuse("dunder attribute"));
                }
                push(&node.value);
            }
            Expr::Subscript(node) => {
                push(&node.value);
                push(&node.slice);
            }
            Expr::List(node) => node.elts.iter().for_each(&mut push),
            Expr::Tuple(node) => node.elts.iter().for_each(&mut push),
            Expr::Dict(node) => {
                for item in &node.items {
                    let Some(key) = &item.key else {
                        return Err(refuse("unsupported dictionary unpacking"));
                    };
                    push(key);
                    push(&item.value);
                }
            }
            Expr::If(node) => {
                push(&node.test);
                push(&node.body);
                push(&node.orelse);
            }
            Expr::Generator(ast::ExprGenerator {
                elt, generators, ..
            })
            | Expr::ListComp(ast::ExprListComp {
                elt, generators, ..
            }) => {
                push(elt);
                for generator in generators {
                    if generator.is_async || !generator.target.is_name_expr() {
                        return Err(refuse("unsupported comprehension"));
                    }
                    push(&generator.target);
                    push(&generator.iter);
                    generator.ifs.iter().for_each(&mut push);
                }
            }
            Expr::Named(_)
            | Expr::Lambda(_)
            | Expr::Set(_)
            | Expr::SetComp(_)
            | Expr::DictComp(_)
            | Expr::Await(_)
            | Expr::Yield(_)
            | Expr::YieldFrom(_)
            | Expr::FString(_)
            | Expr::TString(_)
            | Expr::Starred(_)
            | Expr::Slice(_)
            | Expr::IpyEscapeCommand(_) => return Err(refuse("unsupported expression type")),
        }
    }
    Ok(deepest)
}
