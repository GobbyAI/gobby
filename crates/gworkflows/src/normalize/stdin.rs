use super::segments::ShellSegment;
use super::shell::{ShellScan, ShellToken};

const SCRIPT_BODY_LIMIT: usize = 64 * 1024;

/// A token of a classified segment with its source word. `position` is the token's
/// index in the split token list, or `None` for a token the replacement created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StdinToken {
    pub(crate) token: ShellToken,
    pub(crate) raw: Option<String>,
    pub(crate) position: Option<usize>,
}

/// Classify proven stdin like `-c`; keep opaque input an unknown write.
///
/// `segment` and `previous` come from splitting `scan.tokens`, so their positions index
/// both `scan.tokens` and `raw`, the source word of each scanned token. The replacement
/// is local to classification. The original scan still owns directory transitions,
/// source spans, heredocs and pipeline bookkeeping.
pub(crate) fn shell_stdin_arguments(
    _segment: &ShellSegment,
    _previous: Option<&ShellSegment>,
    _scan: &ShellScan,
    _raw: &[String],
) -> (Vec<StdinToken>, Vec<String>) {
    (Vec::new(), Vec::new())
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
