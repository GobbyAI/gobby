//! The regexes a definition carries, extracted for admission (`regex_validation.py:20-103`), and
//! their compilation through the RULE-N2 matcher.
//!
//! Python skips a carrier whose expression or template fails to parse. Here every carrier this
//! walk sees is executable or unproved, so a parse failure refuses admission (coordinator ruling
//! dec5). Callers leave proven-inert text, the description metadata, out of the definition.

pub mod jinja;

use std::collections::VecDeque;
use std::ops::Range;

use ruff_python_ast::AnyNodeRef;
use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};
use serde_json::Value as Json;

use super::parse::{parse, parse_tokenized};
use super::{ConditionError, ParseCause, Parser};
use crate::matching::patterns;
use crate::normalize::python_source::ast::Expr;
use crate::normalize::python_source::parse_expression;
use crate::templates::Templates;
use jinja::TemplateRefusal;

#[cfg(test)]
#[path = "regex_specs/tests.rs"]
mod tests;

/// How the consuming helper matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchMode {
    /// `re.search`.
    Search,
    /// `re.fullmatch`.
    FullMatch,
}

/// One regex a definition carries, with the match its consumer runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegexSpec {
    /// The carrier's path, as `regex_validation.py` spells it (`effects[0].when`).
    pub field: String,
    pub pattern: String,
    pub mode: MatchMode,
    pub ignore_case: bool,
}

/// Why a definition's regexes are refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegexRefusal {
    /// The expression carrier does not parse.
    Parse(ParseCause),
    /// Python's tokenizer raises `TokenError` on the expression carrier.
    Tokenization,
    /// A string literal holds a lone-surrogate escape, whose value Rust cannot hold.
    Surrogate,
    /// The template carrier cannot be read.
    Template(TemplateRefusal),
    /// The pattern sets the verbose flag (operator item 14).
    VerboseFlag,
    /// The matcher cannot compile the pattern.
    Matcher,
}

/// A refusal and the carrier it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegexAdmissionError {
    pub field: String,
    pub refusal: RegexRefusal,
}

/// Compiles admitted specs and searches with them; production is [`NativeCompiler`].
pub trait PatternCompiler {
    type Prepared;
    fn compile(&mut self, spec: &RegexSpec) -> Result<Self::Prepared, RegexRefusal>;
    /// The byte span of the first match in `subject`.
    fn group0(
        &mut self,
        prepared: &Self::Prepared,
        subject: &str,
    ) -> Result<Option<Range<usize>>, RegexRefusal>;
}

/// RULE-N2's matcher, anchored for `fullmatch` and case-folded for `IGNORECASE`.
pub struct NativeCompiler;

impl PatternCompiler for NativeCompiler {
    type Prepared = patterns::CompiledPattern;

    fn compile(&mut self, spec: &RegexSpec) -> Result<Self::Prepared, RegexRefusal> {
        let flags = if spec.ignore_case { "(?i)" } else { "" };
        let source = match spec.mode {
            MatchMode::Search => format!("{flags}{}", spec.pattern),
            MatchMode::FullMatch => format!("{flags}\\A(?:{})\\z", spec.pattern),
        };
        patterns::compile(&source).map_err(|_| RegexRefusal::Matcher)
    }

    fn group0(
        &mut self,
        prepared: &Self::Prepared,
        subject: &str,
    ) -> Result<Option<Range<usize>>, RegexRefusal> {
        let captures = prepared
            .captures_at(subject, 0)
            .map_err(|_| RegexRefusal::Matcher)?;
        Ok(captures.and_then(|captures| captures.span(0)))
    }
}

/// `any(re.fullmatch(p, s) for s in subjects)` for a pattern compiled in
/// [`MatchMode::FullMatch`]: the anchors are in the pattern, so a match spans its subject.
pub fn fullmatches_any<'s, C: PatternCompiler>(
    compiler: &mut C,
    prepared: &C::Prepared,
    subjects: impl IntoIterator<Item = &'s str>,
) -> Result<bool, RegexRefusal> {
    for subject in subjects {
        if compiler.group0(prepared, subject)? == Some(0..subject.len()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Extract every regex in `definition`, refuse a verbose one before any compile, then compile
/// each in order.
pub fn admit_definition_regexes<C: PatternCompiler>(
    definition: &Json,
    parser: Parser<'_>,
    compiler: &mut C,
) -> Result<Vec<(RegexSpec, C::Prepared)>, RegexAdmissionError> {
    let specs = extract_regex_specs(definition, parser)?;
    if let Some(spec) = specs
        .iter()
        .find(|spec| patterns::uses_verbose_flag(&spec.pattern))
    {
        return Err(refusal(&spec.field, RegexRefusal::VerboseFlag));
    }
    specs
        .into_iter()
        .map(|spec| match compiler.compile(&spec) {
            Ok(prepared) => Ok((spec, prepared)),
            Err(refused) => Err(refusal(&spec.field, refused)),
        })
        .collect()
}

fn refusal(field: &str, refusal: RegexRefusal) -> RegexAdmissionError {
    RegexAdmissionError {
        field: field.to_owned(),
        refusal,
    }
}

/// `iter_definition_regexes`: pattern keys are terminal; every other string is an expression
/// and, when it names a regex filter, a template. Maps keep their insertion order.
pub fn extract_regex_specs(
    definition: &Json,
    parser: Parser<'_>,
) -> Result<Vec<RegexSpec>, RegexAdmissionError> {
    let mut specs = Vec::new();
    // Depth-first in Python's order, without recursion: a definition can nest deeply.
    let mut stack = vec![Frame::Value(definition, String::new())];
    while let Some(frame) = stack.pop() {
        let (value, field) = match frame {
            Frame::Patterns(Json::Array(items), field) => {
                for (index, item) in items.iter().enumerate() {
                    if let Json::String(pattern) = item {
                        specs.push(raw(format!("{field}[{index}]"), pattern));
                    }
                }
                continue;
            }
            Frame::Patterns(Json::String(pattern), field) => {
                specs.push(raw(field, pattern));
                continue;
            }
            Frame::Patterns(..) => continue,
            Frame::Value(value, field) => (value, field),
        };
        match value {
            Json::Object(map) => {
                let start = stack.len();
                for (key, child) in map {
                    let path = if field.is_empty() {
                        key.clone()
                    } else {
                        format!("{field}.{key}")
                    };
                    stack.push(if is_pattern_key(key) {
                        Frame::Patterns(child, path)
                    } else {
                        Frame::Value(child, path)
                    });
                }
                stack[start..].reverse();
            }
            Json::Array(items) => {
                for (index, item) in items.iter().enumerate().rev() {
                    stack.push(Frame::Value(item, format!("{field}[{index}]")));
                }
            }
            Json::String(text) => specs.extend(string_regex_specs(text, &field, parser)?),
            _ => {}
        }
    }
    Ok(specs)
}

/// The regexes one definition string carries, as [`extract_regex_specs`] reads a string value:
/// the literal patterns of its condition helpers, then, when it names a regex filter, its
/// template's filter patterns. `field` names the string in each spec and in a refusal.
pub fn string_regex_specs(
    text: &str,
    field: &str,
    parser: Parser<'_>,
) -> Result<Vec<RegexSpec>, RegexAdmissionError> {
    let mut specs = Vec::new();
    condition_regexes(text, field, parser, &mut specs)?;
    if text.contains("regex_search") || text.contains("regex_replace") {
        let literals = jinja::literal_patterns(text)
            .map_err(|refused| refusal(field, RegexRefusal::Template(refused)))?;
        specs.extend(
            literals
                .into_iter()
                .map(|pattern| raw(field.to_owned(), &pattern)),
        );
    }
    Ok(specs)
}

/// The regexes one definition string carries, for the length cap: the literal patterns of its
/// condition helpers, then those of its template's regex filters.
///
/// The string is read as each on its own, and a reading that does not parse yields no pattern,
/// as in Python (`regex_validation.py:36-103`). The condition is read as the evaluator reads it:
/// after a tokenizer error, with its whitespace joined. Python's cap skips such a condition, and
/// [`string_regex_specs`] refuses it.
pub fn cap_patterns(text: &str) -> Vec<String> {
    let mut specs = Vec::new();
    // The parser normalizes names, so only ASCII text is sure to spell a helper's name plainly.
    if (!text.is_ascii() || names_regex_helper(text))
        && let Ok((tree, false)) = parse(text, &parse_expression)
    {
        helper_regexes(tree.expression(), "", &mut specs);
    }
    let mut patterns: Vec<String> = specs.into_iter().map(|spec| spec.pattern).collect();
    if (text.contains("regex_search") || text.contains("regex_replace"))
        && let Ok(literals) = Templates::literal_patterns(text)
    {
        patterns.extend(literals.into_iter().map(|literal| literal.pattern));
    }
    patterns
}

/// A value still to walk, and its path; a pattern key's value is terminal.
enum Frame<'j> {
    Value(&'j Json, String),
    Patterns(&'j Json, String),
}

fn is_pattern_key(key: &str) -> bool {
    matches!(key, "pattern" | "regex" | "line_regex")
        || key.ends_with("_pattern")
        || key.ends_with("_regex")
}

fn raw(field: String, pattern: &str) -> RegexSpec {
    RegexSpec {
        field,
        pattern: pattern.to_owned(),
        mode: MatchMode::Search,
        ignore_case: false,
    }
}

fn names_regex_helper(expression: &str) -> bool {
    expression.contains("write_paths_match")
        || expression.contains("assistant_response_matches_any")
}

/// `_condition_regexes`, refusing an expression Python skips.
fn condition_regexes(
    expression: &str,
    field: &str,
    parser: Parser<'_>,
    specs: &mut Vec<RegexSpec>,
) -> Result<(), RegexAdmissionError> {
    if !names_regex_helper(expression) {
        return Ok(());
    }
    let refuse = |refused| refusal(field, refused);
    let (tree, surrogate) = match parse_tokenized(expression, parser) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return Err(refuse(RegexRefusal::Tokenization)),
        Err(ConditionError::Deterministic(error)) => match error.cause {
            super::Cause::Parse(cause) => return Err(refuse(RegexRefusal::Parse(cause))),
            _ => return Err(refuse(RegexRefusal::Parse(ParseCause::Syntax))),
        },
        Err(_) => return Err(refuse(RegexRefusal::Parse(ParseCause::Opaque))),
    };
    if surrogate {
        return Err(refuse(RegexRefusal::Surrogate));
    }
    helper_regexes(tree.expression(), field, specs);
    Ok(())
}

/// The literal patterns of `write_paths_match` and of regex-mode
/// `assistant_response_matches_any`, in `ast.walk` order.
fn helper_regexes(root: &Expr, field: &str, specs: &mut Vec<RegexSpec>) {
    let mut queue = VecDeque::from([AnyNodeRef::from(root)]);
    while let Some(node) = queue.pop_front() {
        let mut children = Children(Vec::new());
        node.visit_source_order(&mut children);
        queue.extend(children.0);
        let AnyNodeRef::ExprCall(call) = node else {
            continue;
        };
        let Expr::Name(name) = &*call.func else {
            continue;
        };
        let arguments = &call.arguments;
        let argument = |index: usize, keyword: &str| {
            arguments.args.get(index).or_else(|| {
                arguments
                    .find_keyword(keyword)
                    .map(|keyword| &keyword.value)
            })
        };
        match name.id.as_str() {
            "write_paths_match" => {
                if let Some(Expr::StringLiteral(pattern)) = argument(2, "pattern") {
                    specs.push(RegexSpec {
                        field: field.to_owned(),
                        pattern: pattern.value.to_str().to_owned(),
                        mode: MatchMode::FullMatch,
                        ignore_case: false,
                    });
                }
            }
            "assistant_response_matches_any" => {
                let regex = match argument(1, "regex") {
                    Some(Expr::BooleanLiteral(flag)) => flag.value,
                    Some(Expr::Name(name)) => name.id.as_str() == "true",
                    _ => false,
                };
                if !regex {
                    continue;
                }
                let items = match argument(0, "patterns") {
                    Some(Expr::List(list)) => &list.elts,
                    Some(Expr::Tuple(tuple)) => &tuple.elts,
                    _ => continue,
                };
                for item in items {
                    if let Expr::StringLiteral(pattern) = item {
                        specs.push(RegexSpec {
                            field: field.to_owned(),
                            pattern: pattern.value.to_str().to_owned(),
                            mode: MatchMode::Search,
                            ignore_case: true,
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

/// The direct children of a node, as `ast.iter_child_nodes` lists them. A call's argument list
/// is no node in Python, so its arguments are its call's children.
struct Children<'a>(Vec<AnyNodeRef<'a>>);

impl<'a> SourceOrderVisitor<'a> for Children<'a> {
    fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
        if matches!(node, AnyNodeRef::Arguments(_)) {
            return TraversalSignal::Traverse;
        }
        self.0.push(node);
        TraversalSignal::Skip
    }
}
