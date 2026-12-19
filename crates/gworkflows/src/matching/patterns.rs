//! Compiled user patterns use the linear regex engine first.

mod python;
mod word;

use std::error::Error;
use std::fmt;
use std::ops::Range;

/// The engine selected when compiling a user pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternEngine {
    Linear,
    Fancy,
}

enum CompiledEngine {
    Linear(regex::Regex),
    Fancy(fancy_regex::Regex),
}

/// A reusable user pattern with its selected engine and flag metadata.
pub struct CompiledPattern {
    engine: CompiledEngine,
    /// The form that reads every word test as Python does, run on a subject whose word tests
    /// the native form may misread (see `word`).
    exact: Option<CompiledEngine>,
    verbose: bool,
    /// The last native group is the hidden final newline of a trailing `$` (see `python`).
    final_newline: bool,
}

impl fmt::Debug for CompiledPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledPattern")
            .field("engine", &self.engine())
            .field("verbose", &self.verbose)
            .finish_non_exhaustive()
    }
}

/// Byte spans for the indexed groups of a successful capture search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternCaptures {
    spans: Vec<Option<Range<usize>>>,
}

impl PatternCaptures {
    fn from_spans(count: usize, span: impl FnMut(usize) -> Option<Range<usize>>) -> Self {
        Self {
            spans: (0..count).map(span).collect(),
        }
    }

    /// Group 0 is the whole match. Other groups can be absent from the match.
    pub fn span(&self, index: usize) -> Option<Range<usize>> {
        self.spans.get(index).cloned().flatten()
    }
}

/// Why the linear engine rejected the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinearCompileErrorKind {
    Syntax,
    CompiledTooBig,
    Other,
}

/// The stage at which the fallback engine rejected the pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackCompileErrorKind {
    Parse,
    Compile,
    Other,
}

/// Why a user pattern was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompatibleReason {
    /// Both engines rejected the pattern.
    Engines {
        linear: LinearCompileErrorKind,
        fallback: FallbackCompileErrorKind,
    },
    /// A backreference sits where IGNORECASE applies. Python compares the captured text
    /// case-insensitively there, which neither native engine does.
    CaseInsensitiveBackreference,
    /// The caller of [`compile_bounded`] declined to pay for the programs the pattern builds.
    OverBudget,
}

/// A refused user pattern. The error retains only source-free details.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatternIncompatible {
    pub reason: IncompatibleReason,
    pub verbose: bool,
}

impl fmt::Display for PatternIncompatible {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            IncompatibleReason::Engines { linear, fallback } => write!(
                f,
                "pattern rejected by both regex engines (linear {linear:?}, fallback {fallback:?})"
            ),
            IncompatibleReason::CaseInsensitiveBackreference => {
                f.write_str("pattern refused: case-insensitive backreference")
            }
            IncompatibleReason::OverBudget => f.write_str("pattern refused: compile budget"),
        }
    }
}

impl Error for PatternIncompatible {}

/// A failure while searching with a compiled pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternRuntimeError {
    InvalidStart,
    BacktrackLimitExceeded,
    StackOverflow,
    Other,
}

impl fmt::Display for PatternRuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidStart => "pattern search start is not a UTF-8 boundary",
            Self::BacktrackLimitExceeded => "pattern search exceeded the backtracking limit",
            Self::StackOverflow => "pattern search exhausted the backtracking stack",
            Self::Other => "fallback pattern search failed",
        })
    }
}

impl Error for PatternRuntimeError {}

/// Compile the user pattern as Python reads it (see `python`), trying the fallback only on a
/// linear-engine error.
pub fn compile(pattern: &str) -> Result<CompiledPattern, PatternIncompatible> {
    compile_within(pattern, None)
}

/// [`compile`] with every engine's compiled program held to `size_limit` bytes: the linear
/// engine's program and lazy DFA, and the fallback's delegated programs ([`fallback_plan`]
/// checks those before the fallback builds them). A pattern over the limit is refused by both
/// engines instead of falling back to an unbounded one. `pay` is asked for each batch of
/// programs before any of them is built, with an upper bound on their number, so a caller can
/// charge `size_limit` for each; when it declines, the pattern is refused as over budget.
pub fn compile_bounded(
    pattern: &str,
    size_limit: usize,
    pay: &mut dyn FnMut(usize) -> bool,
) -> Result<CompiledPattern, PatternIncompatible> {
    compile_within(pattern, Some(Bound { size_limit, pay }))
}

/// The limit on each compiled program and the payment asked before each batch of builds.
struct Bound<'a> {
    size_limit: usize,
    pay: &'a mut dyn FnMut(usize) -> bool,
}

fn compile_within(
    pattern: &str,
    mut bound: Option<Bound<'_>>,
) -> Result<CompiledPattern, PatternIncompatible> {
    let verbose = uses_verbose_flag(pattern);
    let python::Translated {
        pattern,
        exact,
        final_newline,
        case_insensitive_backreference,
    } = python::translate(pattern);
    if case_insensitive_backreference {
        return Err(PatternIncompatible {
            reason: IncompatibleReason::CaseInsensitiveBackreference,
            verbose,
        });
    }
    Ok(CompiledPattern {
        engine: compile_engine(&pattern, verbose, bound.as_mut())?,
        exact: exact
            .map(|exact| compile_engine(&exact, verbose, bound.as_mut()))
            .transpose()?,
        verbose,
        final_newline,
    })
}

/// The linear engine for a translated pattern, or the fallback on a linear-engine error; both
/// within the bound when one is given.
fn compile_engine(
    pattern: &str,
    verbose: bool,
    mut bound: Option<&mut Bound<'_>>,
) -> Result<CompiledEngine, PatternIncompatible> {
    let over_budget = PatternIncompatible {
        reason: IncompatibleReason::OverBudget,
        verbose,
    };
    let linear = match bound.as_mut() {
        None => regex::Regex::new(pattern),
        Some(bound) => {
            if !(bound.pay)(1) {
                return Err(over_budget);
            }
            regex::RegexBuilder::new(pattern)
                .size_limit(bound.size_limit)
                .dfa_size_limit(bound.size_limit)
                .build()
        }
    };
    Ok(match linear {
        Ok(regex) => CompiledEngine::Linear(regex),
        Err(linear) => {
            let fallback = match bound {
                None => fancy_regex::Regex::new(pattern).map_err(fallback_kind),
                Some(bound) => {
                    let plan = fallback_plan(pattern);
                    if !(bound.pay)(plan.programs()) {
                        return Err(over_budget);
                    }
                    let limit = bound.size_limit;
                    if plan.runs.iter().all(|run| run_fits(run, limit)) {
                        fancy_regex::RegexBuilder::new(pattern)
                            .delegate_size_limit(limit)
                            .delegate_dfa_size_limit(limit)
                            .build()
                            .map_err(fallback_kind)
                    } else {
                        Err(FallbackCompileErrorKind::Compile)
                    }
                }
            };
            let regex = fallback.map_err(|fallback| PatternIncompatible {
                reason: IncompatibleReason::Engines {
                    linear: match linear {
                        regex::Error::Syntax(_) => LinearCompileErrorKind::Syntax,
                        regex::Error::CompiledTooBig(_) => LinearCompileErrorKind::CompiledTooBig,
                        _ => LinearCompileErrorKind::Other,
                    },
                    fallback,
                },
                verbose,
            })?;
            CompiledEngine::Fancy(regex)
        }
    })
}

fn fallback_kind(error: fancy_regex::Error) -> FallbackCompileErrorKind {
    match error {
        fancy_regex::Error::ParseError(..) => FallbackCompileErrorKind::Parse,
        fancy_regex::Error::CompileError(_) => FallbackCompileErrorKind::Compile,
        _ => FallbackCompileErrorKind::Other,
    }
}

/// The programs the bounded fallback builds for one pattern. fancy-regex 0.11 drops the
/// builder's delegate limits for a pattern with one of its own constructs (its `compile`
/// builds the compiler with default options, compile.rs:500 and :104), so each maximal run of
/// linear-engine nodes is compiled here first within the limit, before the fallback builds its
/// delegates unbounded. A run is bounded whole, which over-approximates the delegates the
/// fallback splits it into. fancy-regex builds one delegate per linear subtree it hands to the
/// linear engine, each holding at least one node that is not a case-sensitive literal (all-
/// literal subtrees become literal instructions), so counting those nodes bounds the
/// delegates. Counted repeats of its own constructs use a counter, not an unrolled copy.
struct FallbackPlan {
    /// The text of each maximal run, compiled within the limit before the fallback build.
    runs: Vec<String>,
    /// An upper bound on the delegates the fallback build compiles.
    delegates: usize,
}

impl FallbackPlan {
    /// The run checks and the delegates: every program the fallback path builds.
    fn programs(&self) -> usize {
        self.runs.len().saturating_add(self.delegates)
    }
}

/// Plans the fallback's builds from its parse tree, which costs only the pattern text. A
/// pattern the fallback cannot parse plans no build: its build reports the parse error.
fn fallback_plan(pattern: &str) -> FallbackPlan {
    let mut plan = FallbackPlan {
        runs: Vec::new(),
        delegates: 0,
    };
    if let Ok(tree) = fancy_regex::Expr::parse_tree(pattern)
        && plan_node(&tree.expr, &mut plan)
    {
        plan.runs.push(run_text(std::slice::from_ref(&tree.expr)));
    }
    plan
}

/// Walks `expr` once and returns whether it holds only linear-engine nodes. The runs inside a
/// node that is not linear are recorded here; a linear node is left to its parent, which
/// records it as part of a run.
fn plan_node(expr: &fancy_regex::Expr, plan: &mut FallbackPlan) -> bool {
    use fancy_regex::Expr;
    let linear = match expr {
        Expr::LookAround(child, _) | Expr::AtomicGroup(child) => {
            plan_alone(child, plan);
            false
        }
        Expr::Conditional {
            condition,
            true_branch,
            false_branch,
        } => {
            for child in [condition, true_branch, false_branch] {
                plan_alone(child, plan);
            }
            false
        }
        Expr::Backref(_)
        | Expr::KeepOut
        | Expr::ContinueFromPreviousMatchEnd
        | Expr::BackrefExistsCondition(_) => false,
        Expr::Concat(children) => plan_children(children, plan, true),
        Expr::Alt(children) => plan_children(children, plan, false),
        Expr::Group(child) | Expr::Repeat { child, .. } => plan_node(child, plan),
        _ => true,
    };
    if linear && !matches!(expr, Expr::Literal { casei: false, .. }) {
        plan.delegates = plan.delegates.saturating_add(1);
    }
    linear
}

/// Plans `child` of a node that is not linear, recording it as a run when it is linear.
fn plan_alone(child: &fancy_regex::Expr, plan: &mut FallbackPlan) {
    if plan_node(child, plan) {
        plan.runs.push(run_text(std::slice::from_ref(child)));
    }
}

/// Plans `children` and returns whether all are linear. When some are not, the linear ones are
/// recorded as runs: adjacent ones together in a concatenation (`adjacent`), else each alone.
fn plan_children(children: &[fancy_regex::Expr], plan: &mut FallbackPlan, adjacent: bool) -> bool {
    let linear: Vec<bool> = children
        .iter()
        .map(|child| plan_node(child, plan))
        .collect();
    if linear.iter().all(|linear| *linear) {
        return true;
    }
    let mut start = 0;
    for (index, child_linear) in linear.iter().enumerate() {
        if !*child_linear {
            if start < index {
                plan.runs.push(run_text(&children[start..index]));
            }
            start = index + 1;
        } else if !adjacent {
            plan.runs
                .push(run_text(std::slice::from_ref(&children[index])));
            start = index + 1;
        }
    }
    if start < children.len() {
        plan.runs.push(run_text(&children[start..]));
    }
    false
}

/// The regex text of the concatenation of `run`, all linear nodes.
fn run_text(run: &[fancy_regex::Expr]) -> String {
    let mut text = String::from("(?:");
    run.iter().for_each(|node| node.to_str(&mut text, 2));
    text.push(')');
    text
}

/// Whether `text`, one run, compiles within `size_limit`.
fn run_fits(text: &str, size_limit: usize) -> bool {
    !matches!(
        regex::RegexBuilder::new(text)
            .size_limit(size_limit)
            .dfa_size_limit(size_limit)
            .build(),
        Err(regex::Error::CompiledTooBig(_))
    )
}

impl CompiledPattern {
    /// The engine that accepted the pattern.
    pub fn engine(&self) -> PatternEngine {
        match self.engine {
            CompiledEngine::Linear(_) => PatternEngine::Linear,
            CompiledEngine::Fancy(_) => PatternEngine::Fancy,
        }
    }

    /// Whether a search of `subject` runs the exact word form: the pattern has a word test the
    /// native engines read differently from Python, and `subject` holds a code point the two
    /// word sets disagree on.
    pub fn uses_exact_word_form(&self, subject: &str) -> bool {
        self.exact.is_some() && word::holds_difference(subject)
    }

    /// The form that reads `subject` as Python does.
    fn form(&self, subject: &str) -> &CompiledEngine {
        match &self.exact {
            Some(exact) if word::holds_difference(subject) => exact,
            _ => &self.engine,
        }
    }

    /// Whether an inline flag group enables verbose mode.
    pub fn uses_verbose_flag(&self) -> bool {
        self.verbose
    }

    /// Return the number of capture groups, excluding the whole match at index 0.
    pub fn group_count(&self) -> usize {
        let count = match &self.engine {
            CompiledEngine::Linear(regex) => regex.captures_len(),
            CompiledEngine::Fancy(regex) => regex.captures_len(),
        };
        count - 1 - usize::from(self.final_newline)
    }

    /// Return the index of a named capture group, if the pattern defines it.
    pub fn group_index(&self, name: &str) -> Option<usize> {
        match &self.engine {
            CompiledEngine::Linear(regex) => regex
                .capture_names()
                .position(|candidate| candidate == Some(name)),
            CompiledEngine::Fancy(regex) => regex
                .capture_names()
                .position(|candidate| candidate == Some(name)),
        }
    }

    /// Search the subject using the engine selected at compile time.
    pub fn search(&self, subject: &str) -> Result<bool, PatternRuntimeError> {
        self.search_with_fallback(subject, fancy_regex::Regex::is_match)
    }

    fn search_with_fallback(
        &self,
        subject: &str,
        fallback_search: impl FnOnce(&fancy_regex::Regex, &str) -> fancy_regex::Result<bool>,
    ) -> Result<bool, PatternRuntimeError> {
        match self.form(subject) {
            CompiledEngine::Linear(regex) => Ok(regex.is_match(subject)),
            CompiledEngine::Fancy(regex) => {
                fallback_search(regex, subject).map_err(fallback_runtime_error)
            }
        }
    }

    /// Exercise the fallback error mapping without changing search limits.
    #[doc(hidden)]
    pub fn search_with_injected_fallback_error(
        &self,
        subject: &str,
        error: fancy_regex::Error,
    ) -> Result<bool, PatternRuntimeError> {
        self.search_with_fallback(subject, |_, _| Err(error))
    }

    /// Search the full subject from a UTF-8 byte boundary and return its capture spans.
    /// The portion before `start` remains visible to anchors and lookbehind.
    pub fn captures_at(
        &self,
        subject: &str,
        start: usize,
    ) -> Result<Option<PatternCaptures>, PatternRuntimeError> {
        self.captures_at_with_fallback(subject, start, |regex| {
            regex.captures_from_pos(subject, start)
        })
    }

    fn captures_at_with_fallback<'subject>(
        &self,
        subject: &'subject str,
        start: usize,
        fallback_captures: impl FnOnce(
            &fancy_regex::Regex,
        )
            -> fancy_regex::Result<Option<fancy_regex::Captures<'subject>>>,
    ) -> Result<Option<PatternCaptures>, PatternRuntimeError> {
        if !subject.is_char_boundary(start) {
            return Err(PatternRuntimeError::InvalidStart);
        }
        match self.form(subject) {
            CompiledEngine::Linear(regex) => {
                Ok(regex.captures_at(subject, start).map(|captures| {
                    self.visible_spans(captures.len(), |index| {
                        captures.get(index).map(|found| found.range())
                    })
                }))
            }
            CompiledEngine::Fancy(regex) => Ok(fallback_captures(regex)
                .map_err(fallback_runtime_error)?
                .map(|captures| {
                    self.visible_spans(captures.len(), |index| {
                        captures.get(index).map(|found| found.start()..found.end())
                    })
                })),
        }
    }

    /// Exercise capture error mapping without changing search limits.
    #[doc(hidden)]
    pub fn captures_at_with_injected_fallback_error(
        &self,
        subject: &str,
        start: usize,
        error: fancy_regex::Error,
    ) -> Result<Option<PatternCaptures>, PatternRuntimeError> {
        self.captures_at_with_fallback(subject, start, |_| Err(error))
    }

    /// The user's groups of a native match: a hidden final newline group is dropped, and the
    /// whole match ends before the newline it matched.
    fn visible_spans(
        &self,
        count: usize,
        span: impl Fn(usize) -> Option<Range<usize>>,
    ) -> PatternCaptures {
        let visible = count - usize::from(self.final_newline);
        let newline = self.final_newline.then(|| span(visible)).flatten();
        PatternCaptures::from_spans(visible, |index| {
            let found = span(index)?;
            Some(match (index, &newline) {
                (0, Some(newline)) => found.start..newline.start,
                _ => found,
            })
        })
    }
}

fn fallback_runtime_error(error: fancy_regex::Error) -> PatternRuntimeError {
    match error {
        fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::BacktrackLimitExceeded) => {
            PatternRuntimeError::BacktrackLimitExceeded
        }
        fancy_regex::Error::RuntimeError(fancy_regex::RuntimeError::StackOverflow) => {
            PatternRuntimeError::StackOverflow
        }
        _ => PatternRuntimeError::Other,
    }
}

// Scan flag-group syntax because an engine may reject the pattern before
// exposing flags. Ignore escaped text, character classes and group comments.
pub(crate) fn uses_verbose_flag(pattern: &str) -> bool {
    let mut rest = pattern.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = match (byte, tail) {
            (b'\\', [_, rest @ ..]) => rest,
            (b'[', tail) => {
                let tail = tail.strip_prefix(b"^").unwrap_or(tail);
                let tail = tail.strip_prefix(b"]").unwrap_or(tail);
                after_unescaped(tail, b']')
            }
            (b'(', [b'?', b'#', comment @ ..]) => after_unescaped(comment, b')'),
            (b'(', [b'?', flags @ ..]) if enables_verbose(flags) => return true,
            _ => tail,
        };
    }
    false
}

fn enables_verbose(flags: &[u8]) -> bool {
    let tail = after_flag_letters(flags);
    let enabled = &flags[..flags.len() - tail.len()];
    let tail = tail.strip_prefix(b"-").map_or(tail, after_flag_letters);
    enabled.contains(&b'x') && matches!(tail.first(), Some(b')' | b':'))
}

fn after_flag_letters(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .position(|byte| !b"aiLmRsUux".contains(byte))
        .unwrap_or(bytes.len());
    &bytes[end..]
}

fn after_unescaped(mut bytes: &[u8], delimiter: u8) -> &[u8] {
    while let Some((&byte, tail)) = bytes.split_first() {
        if byte == delimiter {
            return tail;
        }
        bytes = match (byte, tail) {
            (b'\\', [_, rest @ ..]) => rest,
            _ => tail,
        };
    }
    bytes
}
