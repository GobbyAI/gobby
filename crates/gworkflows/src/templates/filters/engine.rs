//! Capture reads through RULE-N2's shared matcher. Each match is the list of group
//! spans, group 0 first; a group that did not participate is None.

use super::{Error, Range, invalid, patterns};

type Groups = Vec<Option<Range<usize>>>;

fn runtime(error: patterns::PatternRuntimeError) -> Error {
    invalid(error.to_string()).with_source(error)
}

#[test]
fn capture_runtime_error_retains_typed_source() {
    let failure = patterns::PatternRuntimeError::Other;
    let error = runtime(failure);
    assert_eq!(
        std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<patterns::PatternRuntimeError>()),
        Some(&failure),
    );
}

/// An upper bound on one matcher call's work over `subject`, in bytes. The search may scan
/// the whole subject (the linear engine has no step limit), and choosing the form reads
/// every character of a pattern with an exact word form. The fallback engine counts
/// backtracks, and each one may run a delegated scan of the rest of the subject (fancy-regex
/// 0.11.0 `vm.rs:637-660`), so a call that may run it pays its step limit times one more
/// than the subject's bytes.
/// The exact word form's engine is not exposed, so it is charged as the fallback.
fn call_work(pattern: &patterns::CompiledPattern, subject: &str) -> usize {
    /// One fuel: minijinja's cost of one VM instruction (`INSTRUCTION_COST`, `vm/fuel.rs:39`).
    const CALL: usize = 64;
    /// The fallback engine's default steps per search (fancy-regex 0.11.0, `lib.rs:396`).
    const FALLBACK_STEPS: usize = 1_000_000;
    let scan = if pattern.engine() == patterns::PatternEngine::Fancy
        || pattern.uses_exact_word_form(subject)
    {
        FALLBACK_STEPS.saturating_mul(subject.len().saturating_add(1))
    } else {
        subject.len()
    };
    scan.saturating_add(CALL)
}

pub(super) fn first(
    pattern: &patterns::CompiledPattern,
    subject: &str,
    charge: impl Fn(usize) -> Result<(), Error>,
) -> Result<Option<Groups>, Error> {
    charge(call_work(pattern, subject))?;
    captures_at(pattern, subject, 0)
}

fn captures_at(
    pattern: &patterns::CompiledPattern,
    subject: &str,
    start: usize,
) -> Result<Option<Groups>, Error> {
    let found = pattern.captures_at(subject, start).map_err(runtime)?;
    Ok(found.map(|captures| {
        (0..=pattern.group_count())
            .map(|index| captures.span(index))
            .collect()
    }))
}

// After an empty match the scan moves one character on. Python re.sub also
// tries a consuming match at the same offset, so '|a' on 'a' gives '-a-'
// here and '---' in Python (coordinator ruling 64616a35, RULE-N2 evidence
// row captures-zero-width-empty-alternative).
//
// `charge` is paid before each matcher call, for [`call_work`], and before each match is
// stored, for its capture slots.
pub(super) fn all(
    pattern: &patterns::CompiledPattern,
    subject: &str,
    charge: impl Fn(usize) -> Result<(), Error>,
) -> Result<Vec<Groups>, Error> {
    let per_call = call_work(pattern, subject);
    let slots = (pattern.group_count() + 1).saturating_mul(size_of::<Option<Range<usize>>>());
    let mut found = Vec::new();
    let mut start = 0;
    while start <= subject.len() {
        charge(per_call)?;
        let Some(groups) = captures_at(pattern, subject, start)? else {
            break;
        };
        let whole = groups[0].clone().unwrap_or(start..start);
        start = if whole.is_empty() {
            whole.end
                + subject[whole.end..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8)
        } else {
            whole.end
        };
        charge(slots)?;
        found.push(groups);
    }
    Ok(found)
}

pub(super) fn group_count(pattern: &patterns::CompiledPattern) -> usize {
    pattern.group_count()
}

pub(super) fn group_index(pattern: &patterns::CompiledPattern, name: &str) -> Option<usize> {
    pattern.group_index(name)
}
