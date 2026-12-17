//! Dormant branch commit listing for a checkout selected by admission.

use std::ffi::OsString;
use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

use axum::http::StatusCode;
use gobby_core::git_child::{GitChildError, GitExit, GitOutput, run_git};
use serde_json::{Value, json};

/// Return the HTTP status and body for the selected checkout's branch history.
pub async fn list_branch_commits(
    checkout: Option<&Path>,
    branch: &str,
    limit: Option<&str>,
) -> (StatusCode, Value) {
    list_with_git(checkout, branch, limit, |root, args, timeout| {
        run_git(root, args, None, timeout)
    })
    .await
}

async fn list_with_git(
    checkout: Option<&Path>,
    branch: &str,
    limit: Option<&str>,
    git: impl FnOnce(&Path, &[OsString], Duration) -> Result<GitOutput, GitChildError> + Send + 'static,
) -> (StatusCode, Value) {
    let limit = match limit.map(parse_limit).transpose() {
        Ok(limit) => limit.unwrap_or(20),
        Err(body) => return (StatusCode::UNPROCESSABLE_ENTITY, body),
    };
    if !valid_ref(branch) {
        return (
            StatusCode::BAD_REQUEST,
            json!({"detail": format!("Invalid git ref for branch_name: {}", ref_repr(branch))}),
        );
    }
    let Some(checkout) = checkout.map(Path::to_path_buf) else {
        return (StatusCode::OK, json!({"commits": []}));
    };

    let max_count = format!("--max-count={limit}");
    let args = [
        "log",
        "--no-show-signature",
        branch,
        &max_count,
        "--format=%H\t%h\t%s\t%an\t%aI",
    ]
    .map(OsString::from);
    // Start in the admitted directory and let Git discover the enclosing repository.
    let output =
        tokio::task::spawn_blocking(move || git(&checkout, &args, Duration::from_secs(15))).await;
    let commits = match output {
        Ok(Ok(output)) if output.status == GitExit::Code(0) => parse_commits(&output.stdout),
        _ => Vec::new(),
    };
    (StatusCode::OK, json!({"commits": commits}))
}

fn parse_limit(raw: &str) -> Result<u8, Value> {
    let (kind, message, context) = match integer_text(raw) {
        Some(number) if number.len() > 4300 && raw.starts_with(&number) => (
            "int_parsing_size",
            "Unable to parse input string as an integer, exceeded maximum size",
            None,
        ),
        Some(number) if number.len() <= 4300 => match number.parse::<i16>() {
            Ok(limit @ 1..=100) => return Ok(limit as u8),
            Ok(limit) if limit < 1 => limit_below_minimum(),
            Err(_) if number.starts_with('-') => limit_below_minimum(),
            _ => (
                "less_than_equal",
                "Input should be less than or equal to 100",
                Some(json!({"le": 100})),
            ),
        },
        _ => (
            "int_parsing",
            "Input should be a valid integer, unable to parse string as an integer",
            None,
        ),
    };
    let mut detail = json!({"type": kind, "loc": ["query", "limit"], "msg": message, "input": raw});
    if let Some(context) = context {
        detail["ctx"] = context;
    }
    Err(json!({"detail": [detail]}))
}

fn limit_below_minimum() -> (&'static str, &'static str, Option<Value>) {
    (
        "greater_than_equal",
        "Input should be greater than or equal to 1",
        Some(json!({"ge": 1})),
    )
}

fn integer_text(raw: &str) -> Option<String> {
    let text = raw.trim();
    let (sign, text) = match text.as_bytes().first()? {
        b'+' => ("", &text[1..]),
        b'-' => ("-", &text[1..]),
        _ => ("", text),
    };
    let whole = match text.split_once('.') {
        Some((whole, zeros)) if !zeros.is_empty() && zeros.bytes().all(|b| b == b'0') => whole,
        Some(_) => return None,
        None => text,
    };
    let significant = if whole.starts_with('0') {
        match whole.trim_start_matches(['0', '_']) {
            "" => &whole[whole.len() - 1..],
            rest => rest,
        }
    } else {
        whole
    };
    if significant.starts_with('_') || significant.ends_with('_') || significant.contains("__") {
        return None;
    }
    let digits = significant.replace('_', "");
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| format!("{sign}{digits}"))
}

pub(super) fn valid_ref(branch: &str) -> bool {
    // Python's `$` also matches immediately before one terminal newline.
    let matched = branch.strip_suffix('\n').unwrap_or(branch);
    !matched.is_empty()
        && !matched.contains("..")
        && !matched.starts_with('-')
        && matched
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._/-".contains(&byte))
}

pub(super) fn ref_repr(branch: &str) -> String {
    let quote = if branch.contains('\'') && !branch.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::with_capacity(branch.len() + 2);
    result.push(quote);
    for character in branch.chars() {
        match character {
            '\\' => result.push_str("\\\\"),
            '\t' => result.push_str("\\t"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            character if character == quote => {
                result.push('\\');
                result.push(character);
            }
            character
                if character.is_control() || (character.is_whitespace() && character != ' ') =>
            {
                let code = u32::from(character);
                let _ = if code <= 0xff {
                    write!(result, "\\x{code:02x}")
                } else {
                    write!(result, "\\u{code:04x}")
                };
            }
            character => result.push(character),
        }
    }
    result.push(quote);
    result
}

fn parse_commits(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .trim()
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let mut fields = line.splitn(5, '\t');
            Some(json!({
                "sha": fields.next()?,
                "short_sha": fields.next()?,
                "message": fields.next()?,
                "author": fields.next()?,
                "date": fields.next()?,
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests;
