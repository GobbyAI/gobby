//! `gobby skills doc [-o PATH] [--format markdown|json]`: a table or JSON list of the
//! global skills, as Python renders it.

use std::io;

use reqwest::Method;
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};

use super::{
    is_option, split_option, stdout, summaries_json, unknown_option, usage_error, Skill, SkillList,
};
use crate::command::operator::{
    escape_terminal_multiline, escape_terminal_text, OperatorClient, OperatorOutput,
};
use crate::command::CommandError;

const COMMAND: &str = "gobby skills doc";
const USAGE: &str = "Usage: gobby skills doc [OPTIONS]";
const HELP: &str = concat!(
    "Usage: gobby skills doc [OPTIONS]\n",
    "\n  Generate documentation for installed skills.\n\n",
    "  Creates a markdown table or JSON list of all installed skills. Use --output\n",
    "  to write to a file instead of stdout.\n\nOptions:\n",
    "  -o, --output TEXT         Output file path\n",
    "  --format [markdown|json]  Output format\n",
    "  --help                    Show this message and exit.\n",
);

struct Options<'a> {
    output: Option<&'a str>,
    json: bool,
}

pub(super) async fn run<'a>(
    args: impl Iterator<Item = &'a str>,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let Some(options) = parse(args)? else {
        return Ok(stdout(HELP.into()));
    };
    // Python lists the global skills with its default page of 50.
    let reply = client
        .request(
            Method::GET,
            &["api", "skills"],
            &[("limit", "50")],
            None,
            None,
        )
        .await?
        .into_json()?;
    let SkillList { skills } = serde_json::from_value(reply)
        .map_err(|_| CommandError::connection("invalid skills list response"))?;
    if skills.is_empty() {
        return Ok(stdout("No skills installed.\n".into()));
    }
    let content = if options.json {
        summaries_json(&skills)?
    } else {
        markdown(&skills)
    };

    let Some(path) = options.output else {
        let mut output = escape_terminal_multiline(&content).into_owned();
        output.push('\n');
        return Ok(stdout(output));
    };
    // The file holds the document as rendered; only terminal echoes are escaped.
    // Python writes through `Path(output)`, so the write and its OSError use that form.
    let target = pure_path(path);
    match std::fs::write(&target, content) {
        Ok(()) => Ok(stdout(format!(
            "Written to {}\n",
            escape_terminal_text(path)
        ))),
        Err(error) => Err(CommandError {
            code: 1,
            message: escape_terminal_text(&format!(
                "Error: Failed to write documentation to {path}: {}",
                os_error(&error, &target)
            ))
            .into_owned(),
        }),
    }
}

fn parse<'a>(mut args: impl Iterator<Item = &'a str>) -> Result<Option<Options<'a>>, CommandError> {
    let mut help = false;
    let mut output = None;
    let mut format = None;
    let mut extra = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--" {
            extra.extend(args.by_ref());
            break;
        }
        if !is_option(arg) {
            extra.push(arg);
            continue;
        }
        let (option, inline) = split_option(arg);
        match option {
            "--help" if inline.is_some() => {
                return Err(CommandError::usage(
                    "Error: Option '--help' does not take a value.",
                ));
            }
            "--help" => help = true,
            "--output" | "-o" | "--format" => {
                let value = inline.or_else(|| args.next()).ok_or_else(|| {
                    CommandError::usage(format!("Error: Option '{option}' requires an argument."))
                })?;
                if option == "--format" {
                    format = Some(value);
                } else {
                    output = Some(value);
                }
            }
            _ => {
                return Err(unknown_option(
                    arg,
                    &["--format", "--help", "--output"],
                    USAGE,
                    COMMAND,
                ))
            }
        }
    }
    if help {
        return Ok(None);
    }
    let json = match format {
        None | Some("markdown") => false,
        Some("json") => true,
        Some(value) => {
            return Err(usage_error(
                USAGE,
                COMMAND,
                &format!(
                    "Invalid value for '--format': '{value}' is not one of 'markdown', 'json'."
                ),
            ));
        }
    };
    if !extra.is_empty() {
        let arguments = if extra.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        return Err(usage_error(
            USAGE,
            COMMAND,
            &format!("Got unexpected extra {arguments} ({})", extra.join(" ")),
        ));
    }
    Ok(Some(Options { output, json }))
}

/// Python's `format_skills_markdown_table`, lines joined without a final newline.
fn markdown(skills: &[Skill]) -> String {
    let mut lines = vec![
        "# Installed Skills".to_owned(),
        String::new(),
        "| Name | Description | Category | Enabled |".to_owned(),
        "|------|-------------|----------|---------|".to_owned(),
    ];
    for skill in skills {
        let category = skill
            .category()
            .as_str()
            .filter(|category| !category.is_empty())
            .unwrap_or("-");
        let description = skill.description.as_deref().unwrap_or_default();
        // Python cuts by code point: the first 50 and an ellipsis when longer.
        let description = match description.char_indices().nth(50) {
            Some((end, _)) => format!("{}...", &description[..end]),
            None => description.to_owned(),
        };
        let enabled = if skill.enabled { '✓' } else { '✗' };
        lines.push(format!(
            "| {} | {} | {} | {enabled} |",
            pipes(&skill.name),
            pipes(&description),
            pipes(category),
        ));
    }
    lines.join("\n")
}

fn pipes(text: &str) -> String {
    text.replace('|', "\\|")
}

/// Python's `str(OSError)`: `[Errno N] strerror: 'path'`.
fn os_error(error: &io::Error, path: &str) -> String {
    let Some(code) = error.raw_os_error() else {
        return error.to_string();
    };
    let text = error.to_string();
    let strerror = text
        .strip_suffix(&format!(" (os error {code})"))
        .unwrap_or(&text);
    format!("[Errno {code}] {strerror}: {}", python_repr(path))
}

/// Python's `str(PurePosixPath(text))`: empty and `.` parts drop, and a leading `//`
/// (exactly two slashes) survives as its own root.
fn pure_path(text: &str) -> String {
    let root = if text.starts_with("//") && !text.starts_with("///") {
        "//"
    } else if text.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    let path = format!("{root}{}", parts.join("/"));
    if path.is_empty() {
        ".".to_owned()
    } else {
        path
    }
}

/// Python's `repr` of a string: its quote choice, backslash escapes, and `\xNN`,
/// `\uNNNN` or `\UNNNNNNNN` for every code point `str.isprintable` rejects.
fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::with_capacity(text.len() + 2);
    output.push(quote);
    for character in text.chars() {
        match character {
            '\\' => output.push_str(r"\\"),
            '\t' => output.push_str(r"\t"),
            '\n' => output.push_str(r"\n"),
            '\r' => output.push_str(r"\r"),
            _ if character == quote => {
                output.push('\\');
                output.push(quote);
            }
            _ if is_printable(character) => output.push(character),
            _ => {
                let code = u32::from(character);
                let escape = if code < 0x100 {
                    format!(r"\x{code:02x}")
                } else if code < 0x1_0000 {
                    format!(r"\u{code:04x}")
                } else {
                    format!(r"\U{code:08x}")
                };
                output.push_str(&escape);
            }
        }
    }
    output.push(quote);
    output
}

/// Python's `str.isprintable` for one code point: the space is the only printable separator.
fn is_printable(character: char) -> bool {
    character == ' '
        || !matches!(
            character.general_category(),
            GeneralCategory::Control
                | GeneralCategory::Format
                | GeneralCategory::Surrogate
                | GeneralCategory::PrivateUse
                | GeneralCategory::Unassigned
                | GeneralCategory::LineSeparator
                | GeneralCategory::ParagraphSeparator
                | GeneralCategory::SpaceSeparator
        )
}
