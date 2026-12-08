//! Python source parsing for rule evaluation, pinned to the Python 3.14 grammar.
//!
//! A token preflight bounds structural depth before Ruff's recursive parser runs, Ruff's
//! stacker guard covers the parser's own recursion, and every tree is released iteratively.
//! Callers walk the trees iteratively too: Ruff's recursive visitors are not safe on them.

mod depth;
mod release;

use std::fmt;

use ruff_python_ast::{Mod, ModExpression, ModModule, PythonVersion};
use ruff_python_parser::{
    LexicalErrorType, Mode, ParseErrorType, ParseOptions, Parsed, parse_unchecked,
};

pub use depth::DepthLimit;
pub use ruff_python_ast as ast;
pub use ruff_python_parser::UnsupportedSyntaxErrorKind;

use release::Released;

/// Why a source was refused. No variant holds source text or a parser message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PythonSourceError {
    /// The parser reported a syntax error. `reason` names the parser's error variant.
    Syntax { reason: &'static str },
    /// The source uses syntax that Python 3.14 does not accept.
    UnsupportedSyntax { kind: UnsupportedSyntaxErrorKind },
    /// The parser broke its contract with this adapter, such as returning the other mode's tree.
    OpaqueParserFailure,
    /// The source passed a structural limit before parsing.
    Depth { limit: DepthLimit },
    /// A recoverable allocation in this crate's own buffers failed.
    Resource,
}

/// A parsed module. It lends its tree and releases it iteratively when dropped.
pub struct ModuleAst(Released<ModModule>);

impl ModuleAst {
    pub fn module(&self) -> &ast::ModModule {
        &self.0.0
    }

    pub fn body(&self) -> &[ast::Stmt] {
        &self.0.0.body
    }
}

impl fmt::Debug for ModuleAst {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModuleAst")
            .field("statements", &self.body().len())
            .finish_non_exhaustive()
    }
}

/// A parsed expression. It lends its tree and releases it iteratively when dropped.
pub struct ExpressionAst(Released<ModExpression>);

impl ExpressionAst {
    pub fn expression(&self) -> &ast::Expr {
        &self.0.0.body
    }
}

impl fmt::Debug for ExpressionAst {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExpressionAst")
            .finish_non_exhaustive()
    }
}

/// Parse a module (`exec` mode).
pub fn parse_module(source: &str) -> Result<ModuleAst, PythonSourceError> {
    parse_module_with_parser(source, ruff)
}

/// Parse a single expression (`eval` mode).
pub fn parse_expression(source: &str) -> Result<ExpressionAst, PythonSourceError> {
    parse_expression_with_parser(source, ruff)
}

/// Test seam: `parse_module` with the Ruff call replaced. The preflight and mapping are real.
#[doc(hidden)]
pub fn parse_module_with_parser(
    source: &str,
    parser: fn(&str, Mode) -> Parsed<Mod>,
) -> Result<ModuleAst, PythonSourceError> {
    match parse_with(source, Mode::Module, parser)? {
        Mod::Module(module) => Ok(ModuleAst(Released(module))),
        other => Err(wrong_mode(other)),
    }
}

/// Test seam: `parse_expression` with the Ruff call replaced. The preflight and mapping are real.
#[doc(hidden)]
pub fn parse_expression_with_parser(
    source: &str,
    parser: fn(&str, Mode) -> Parsed<Mod>,
) -> Result<ExpressionAst, PythonSourceError> {
    match parse_with(source, Mode::Expression, parser)? {
        Mod::Expression(expression) => Ok(ExpressionAst(Released(expression))),
        other => Err(wrong_mode(other)),
    }
}

fn ruff(source: &str, mode: Mode) -> Parsed<Mod> {
    parse_unchecked(
        source,
        ParseOptions::from(mode).with_target_version(PythonVersion::PY314),
    )
}

fn parse_with(
    source: &str,
    mode: Mode,
    parser: fn(&str, Mode) -> Parsed<Mod>,
) -> Result<Mod, PythonSourceError> {
    depth::preflight(source, mode)?;
    let parsed = parser(source, mode);
    let refusal = refusal(&parsed);
    let tree = parsed.into_syntax();
    match refusal {
        None => Ok(tree),
        Some(error) => {
            release::discard(tree);
            Err(error)
        }
    }
}

fn wrong_mode(tree: Mod) -> PythonSourceError {
    release::discard(tree);
    PythonSourceError::OpaqueParserFailure
}

// Ruff's version check is a separate list that `into_result` ignores, so both lists are read.
fn refusal(parsed: &Parsed<Mod>) -> Option<PythonSourceError> {
    if let Some(error) = parsed.errors().first() {
        return Some(PythonSourceError::Syntax {
            reason: parse_reason(&error.error),
        });
    }
    parsed
        .unsupported_syntax_errors()
        .first()
        .map(|error| PythonSourceError::UnsupportedSyntax { kind: error.kind })
}

// Both `OtherError` variants carry Ruff's free-text syntax messages for user source (77 parser
// sites and 3 lexer sites in 0.0.23), so they are syntax errors. No arm keeps the text.
fn parse_reason(error: &ParseErrorType) -> &'static str {
    match error {
        ParseErrorType::Lexical(error) => lexical_reason(error),
        ParseErrorType::OtherError(_) => "OtherError",
        ParseErrorType::StringAnnotationError(_) => "StringAnnotationError",
        ParseErrorType::EmptySlice => "EmptySlice",
        ParseErrorType::EmptyGlobalNames => "EmptyGlobalNames",
        ParseErrorType::EmptyNonlocalNames => "EmptyNonlocalNames",
        ParseErrorType::EmptyDeleteTargets => "EmptyDeleteTargets",
        ParseErrorType::EmptyImportNames => "EmptyImportNames",
        ParseErrorType::EmptyTypeParams => "EmptyTypeParams",
        ParseErrorType::UnparenthesizedNamedExpression => "UnparenthesizedNamedExpression",
        ParseErrorType::UnparenthesizedTupleExpression => "UnparenthesizedTupleExpression",
        ParseErrorType::UnparenthesizedGeneratorExpression => "UnparenthesizedGeneratorExpression",
        ParseErrorType::InvalidLambdaExpressionUsage => "InvalidLambdaExpressionUsage",
        ParseErrorType::InvalidYieldExpressionUsage => "InvalidYieldExpressionUsage",
        ParseErrorType::InvalidStarredExpressionUsage => "InvalidStarredExpressionUsage",
        ParseErrorType::InvalidStarPatternUsage => "InvalidStarPatternUsage",
        ParseErrorType::InvalidMatchPatternTarget => "InvalidMatchPatternTarget",
        ParseErrorType::ParamAfterVarKeywordParam => "ParamAfterVarKeywordParam",
        ParseErrorType::NonDefaultParamAfterDefaultParam => "NonDefaultParamAfterDefaultParam",
        ParseErrorType::VarParameterWithDefault => "VarParameterWithDefault",
        ParseErrorType::InvalidAssignmentTarget => "InvalidAssignmentTarget",
        ParseErrorType::InvalidNamedAssignmentTarget => "InvalidNamedAssignmentTarget",
        ParseErrorType::InvalidAnnotatedAssignmentTarget => "InvalidAnnotatedAssignmentTarget",
        ParseErrorType::InvalidAugmentedAssignmentTarget => "InvalidAugmentedAssignmentTarget",
        ParseErrorType::InvalidDeleteTarget => "InvalidDeleteTarget",
        ParseErrorType::PositionalAfterKeywordArgument => "PositionalAfterKeywordArgument",
        ParseErrorType::PositionalAfterKeywordUnpacking => "PositionalAfterKeywordUnpacking",
        ParseErrorType::InvalidArgumentUnpackingOrder => "InvalidArgumentUnpackingOrder",
        ParseErrorType::IterableUnpackingInComprehension => "IterableUnpackingInComprehension",
        ParseErrorType::SimpleStatementsOnSameLine => "SimpleStatementsOnSameLine",
        ParseErrorType::SimpleAndCompoundStatementOnSameLine => {
            "SimpleAndCompoundStatementOnSameLine"
        }
        ParseErrorType::ExpectedKeywordParam => "ExpectedKeywordParam",
        ParseErrorType::ExpectedRealNumber => "ExpectedRealNumber",
        ParseErrorType::ExpectedImaginaryNumber => "ExpectedImaginaryNumber",
        ParseErrorType::ExpectedExpression => "ExpectedExpression",
        ParseErrorType::ExpectedToken { .. } => "ExpectedToken",
        ParseErrorType::UnexpectedIndentation => "UnexpectedIndentation",
        ParseErrorType::UnexpectedTokenAfterAsync(_) => "UnexpectedTokenAfterAsync",
        ParseErrorType::UnexpectedIpythonEscapeCommand => "UnexpectedIpythonEscapeCommand",
        ParseErrorType::UnexpectedExpressionToken => "UnexpectedExpressionToken",
        ParseErrorType::FStringError(_) => "FStringError",
        ParseErrorType::TStringError(_) => "TStringError",
    }
}

fn lexical_reason(error: &LexicalErrorType) -> &'static str {
    match error {
        LexicalErrorType::StringError => "StringError",
        LexicalErrorType::UnclosedStringError => "UnclosedStringError",
        LexicalErrorType::UnicodeError => "UnicodeError",
        LexicalErrorType::MissingUnicodeLbrace => "MissingUnicodeLbrace",
        LexicalErrorType::MissingUnicodeRbrace => "MissingUnicodeRbrace",
        LexicalErrorType::IndentationError => "IndentationError",
        LexicalErrorType::UnrecognizedToken { .. } => "UnrecognizedToken",
        LexicalErrorType::FStringError(_) => "LexicalFStringError",
        LexicalErrorType::TStringError(_) => "LexicalTStringError",
        LexicalErrorType::InvalidByteLiteral => "InvalidByteLiteral",
        LexicalErrorType::LineContinuationError => "LineContinuationError",
        LexicalErrorType::Eof => "Eof",
        LexicalErrorType::OtherError(_) => "LexicalOtherError",
    }
}

#[cfg(test)]
#[path = "python_source/tests.rs"]
mod tests;
