//! Per-command operand grammars (`_normalization_operands.py`).
//!
//! Each helper knows one command's option grammar well enough to say which of its
//! operands name filesystem targets; the segment classifier decides what they mean.

use super::paths::{
    basename, join, normpath, pure_path, rebase_shell_path, rebase_shell_paths, unique,
};
use super::shell::{contains_unexpanded_shell_reference, control_word, looks_path_target};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use std::collections::BTreeSet;
use std::path::Path;

const CURL_SHORT_OPTIONS_WITH_VALUES: &str = "AbcCdDeEFHKmoPQrTtuwxXYz";
const LONG_FLAGS_SHADOWING_VALUE_OPTIONS: &[&str] = &["--strip"];
const INSTALL_LONG_DIRECTORY_CANDIDATES: &[&str] = &["--debug", "--directory"];
pub(crate) const SORT_VALUE_OPTIONS: &[&str] = &[
    "--output",
    "--key",
    "--field-separator",
    "--buffer-size",
    "--temporary-directory",
    "--files0-from",
    "--compress-program",
    "--random-source",
    "--batch-size",
    "--parallel",
];
const TAR_VALUE_OPTIONS: &[&str] = &[
    "--directory",
    "--cd",
    "--file",
    "--files-from",
    "--exclude",
    "--exclude-from",
    "--strip-components",
    "--group",
    "--exclude-tag",
    "--exclude-tag-all",
    "--exclude-tag-under",
    "--exclude-ignore",
    "--exclude-ignore-recursive",
    "--to-command",
];
const TAR_FLAG_OPTIONS: &[&str] = &[
    "--extract",
    "--get",
    "--absolute-names",
    "--absolute-paths",
    "--insecure",
    "--to-stdout",
    "--diff",
    "--delete",
    "--dereference",
    "--gzip",
    "--gunzip",
    "--exclude-backups",
    "--exclude-caches",
    "--exclude-caches-all",
    "--exclude-caches-under",
    "--exclude-vcs",
    "--exclude-vcs-ignores",
    "--verbose",
    "--keep-old-files",
    "--keep-newer-files",
    "--preserve-permissions",
    "--same-permissions",
    "--no-same-owner",
    "--no-same-permissions",
    "--numeric-owner",
    "--touch",
    "--unlink-first",
    "--bzip2",
    "--xz",
    "--zstd",
    "--lzma",
    "--compress",
    "--uncompress",
];
const SEARCH_OPTIONS_WITH_VALUES: &[&str] = &[
    "-A",
    "-B",
    "-C",
    "-d",
    "-D",
    "-e",
    "-f",
    "-g",
    "-m",
    "--after-context",
    "--before-context",
    "--context",
    "--directories",
    "--devices",
    "--file",
    "--glob",
    "--max-count",
    "--regexp",
];
const RG_VALUE_OPTIONS: &[&str] = &[
    "-t",
    "-T",
    "-r",
    "-j",
    "-M",
    "-E",
    "--type",
    "--type-not",
    "--replace",
    "--threads",
    "--max-columns",
    "--encoding",
    "--max-depth",
    "--iglob",
    "--ignore-file",
    "--pre",
    "--pre-glob",
    "--dfa-size-limit",
    "--regex-size-limit",
    "--engine",
    "--max-filesize",
    "--type-add",
    "--type-clear",
    "--color",
    "--colors",
    "--context-separator",
    "--field-context-separator",
    "--field-match-separator",
    "--hostname-bin",
    "--hyperlink-format",
    "--path-separator",
    "--sort",
    "--sortr",
    "--generate",
];
const GIT_SEARCH_VALUE_OPTIONS: &[&str] = &["--max-depth", "--threads"];
const GREP_VALUE_OPTIONS: &[&str] = &[
    "--include",
    "--exclude",
    "--exclude-dir",
    "--exclude-from",
    "--include-dir",
    "--label",
    "--binary-files",
    "--group-separator",
];
const FIND_MUTATION_PREDICATES: &[&str] = &[
    "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fls", "-fprintf",
];

/// Every abbreviation of `--directories` GNU grep accepts (at least `--di`).
fn grep_directory_option(option: &str) -> bool {
    option.len() >= 4 && "--directories".starts_with(option)
}

fn chars_from(text: &str, skip: usize) -> &str {
    text.char_indices()
        .nth(skip)
        .map_or("", |(index, _)| &text[index..])
}

fn value_options(cmd: &str) -> (&'static str, &'static [&'static str]) {
    match cmd {
        "touch" => ("Adrt", &["--date", "--reference", "--time"]),
        "mkdir" => ("m", &["--mode"]),
        "mv" | "ln" => ("St", &["--suffix", "--target-directory"]),
        "cp" => (
            "St",
            &[
                "--no-preserve",
                "--sparse",
                "--suffix",
                "--target-directory",
            ],
        ),
        "install" => (
            "gmoSt",
            &[
                "--group",
                "--mode",
                "--owner",
                "--strip-program",
                "--suffix",
                "--target-directory",
            ],
        ),
        _ => ("", &[]),
    }
}

/// Separate sort's output target from input and option operands.
pub(crate) fn sort_output_paths(parts: &[String]) -> (bool, Vec<String>) {
    let mut paths = Vec::new();
    let mut writes = false;
    let mut index = 1;
    while index < parts.len() {
        let word = parts[index].as_str();
        if word == "--" {
            break;
        }
        let option =
            resolve_long_option(word.split('=').next().unwrap_or(word), SORT_VALUE_OPTIONS);
        if option == Some("--output") && word.contains('=') {
            writes = true;
            paths.push(
                word.split_once('=')
                    .map_or("", |(_, value)| value)
                    .to_owned(),
            );
        } else if word == "-o" || option == Some("--output") {
            writes = true;
            index += 1;
            if let Some(value) = parts.get(index) {
                paths.push(value.clone());
            }
        } else if word.starts_with('-') && !word.starts_with("--") {
            for (offset, letter) in word.chars().skip(1).enumerate() {
                if "oktST".contains(letter) {
                    let mut value = chars_from(word, offset + 2).to_owned();
                    if value.is_empty() {
                        index += 1;
                        value = parts.get(index).cloned().unwrap_or_default();
                    }
                    if letter == 'o' {
                        writes = true;
                        if !value.is_empty() {
                            paths.push(value);
                        }
                    }
                    break;
                }
            }
        } else if option.is_some() && !word.contains('=') {
            index += 1;
        }
        index += 1;
    }
    (writes, paths)
}

/// Track tar extraction directories without treating archive names as options.
pub(crate) fn tar_extract_paths(parts: &[String], cwd: Option<&str>) -> (bool, Vec<String>, bool) {
    let mut extracts = false;
    let mut to_stdout = false;
    let mut absolute_names = false;
    let mut unmodelled = false;
    let mut directories = Vec::new();
    let mut directory = cwd.map(str::to_owned);
    let scope: Vec<&str> = TAR_FLAG_OPTIONS
        .iter()
        .chain(TAR_VALUE_OPTIONS)
        .copied()
        .collect();
    let mut index = 1;
    while index < parts.len() {
        let word = parts[index].as_str();
        if word == "--" {
            if extracts && index + 1 < parts.len() {
                directories.extend(rebase_shell_paths(&["."], directory.as_deref()));
            }
            break;
        }
        let option = resolve_long_option(word.split('=').next().unwrap_or(word), &scope);
        if word.starts_with("--") && option.is_none_or(|option| option == "--to-command") {
            unmodelled = true;
        }
        match option {
            Some("--extract" | "--get") => extracts = true,
            Some("--absolute-names" | "--absolute-paths" | "--insecure") => absolute_names = true,
            Some("--to-stdout") => to_stdout = true,
            Some("--directory" | "--cd") if word.contains('=') => {
                let value = word.split_once('=').map_or("", |(_, value)| value);
                let next = rebase_shell_path(value, directory.as_deref());
                directories.push(next.clone());
                directory = Some(next);
            }
            Some(option) if TAR_VALUE_OPTIONS.contains(&option) => {
                if option == "--files-from" {
                    unmodelled = true;
                }
                index += 1;
                if word.contains('=') {
                    continue;
                }
                if matches!(option, "--directory" | "--cd")
                    && let Some(value) = parts.get(index)
                {
                    let next = rebase_shell_path(value, directory.as_deref());
                    directories.push(next.clone());
                    directory = Some(next);
                }
            }
            _ if (word.starts_with('-') && !word.starts_with("--"))
                || (index == 1 && !word.is_empty() && !word.starts_with('-')) =>
            {
                let old_style = !word.starts_with('-');
                let options = if old_style { word } else { &word[1..] };
                for (offset, letter) in options.chars().enumerate() {
                    match letter {
                        'x' => extracts = true,
                        'O' => to_stdout = true,
                        'P' => absolute_names = true,
                        'f' | 'C' | 'T' | 'X' | 'I' | 'b' => {
                            if letter == 'T' {
                                unmodelled = true;
                            }
                            let mut value = if old_style {
                                String::new()
                            } else {
                                chars_from(options, offset + 1).to_owned()
                            };
                            if value.is_empty() {
                                index += 1;
                                value = parts.get(index).cloned().unwrap_or_default();
                            }
                            if letter == 'C' && !value.is_empty() {
                                let next = rebase_shell_path(&value, directory.as_deref());
                                directories.push(next.clone());
                                directory = Some(next);
                            }
                            if !old_style {
                                break;
                            }
                        }
                        _ if !"xvzjJZpkmUoOPB".contains(letter) => unmodelled = true,
                        _ => {}
                    }
                }
            }
            // A member named before a later -C extracts in the earlier directory.
            _ if !word.starts_with('-') => {
                directories.extend(rebase_shell_paths(&["."], directory.as_deref()));
            }
            _ => {}
        }
        index += 1;
    }
    let unknown = absolute_names || unmodelled;
    let directories = if directories.is_empty() {
        rebase_shell_paths(&["."], cwd)
    } else {
        directories
    };
    (
        extracts && (unknown || !to_stdout),
        unique(directories),
        unknown,
    )
}

/// Resolve `option` exactly or as GNU's unambiguous abbreviation of one of `names`.
pub(crate) fn resolve_long_option<'a, S: AsRef<str>>(
    option: &str,
    names: &'a [S],
) -> Option<&'a str> {
    if let Some(name) = names.iter().find(|name| name.as_ref() == option) {
        return Some(name.as_ref());
    }
    if LONG_FLAGS_SHADOWING_VALUE_OPTIONS.contains(&option) {
        return None;
    }
    let mut matches = names
        .iter()
        .map(AsRef::as_ref)
        .filter(|name| name.starts_with(option));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Operands, the `-t`/`--target-directory` value, and install directory mode.
pub(crate) fn file_command_operands(
    cmd: &str,
    parts: &[String],
) -> (Vec<String>, Option<String>, bool) {
    let (short_values, long_values) = value_options(cmd);
    if cmd == "install" {
        let bsd =
            parse_file_command_operands(cmd, parts, &short_values.replace('S', ""), long_values);
        if bsd.2 {
            return bsd;
        }
    }
    parse_file_command_operands(cmd, parts, short_values, long_values)
}

fn parse_file_command_operands(
    cmd: &str,
    parts: &[String],
    short_values: &str,
    long_values: &[&str],
) -> (Vec<String>, Option<String>, bool) {
    let mut operands = Vec::new();
    let mut target_directory = None;
    let mut creates_directories = false;
    let mut after_options = false;
    let mut index = 1;
    while index < parts.len() {
        let part = parts[index].as_str();
        index += 1;
        if part.is_empty() || control_word(part) {
            continue;
        }
        if after_options || part == "-" || !part.starts_with('-') {
            operands.push(part.to_owned());
            continue;
        }
        if part == "--" {
            after_options = true;
            continue;
        }
        let (option, value): (String, Option<String>) = if part.starts_with("--") {
            let (name, attached) = match part.split_once('=') {
                Some((name, attached)) => (name, Some(attached.to_owned())),
                None => (part, None),
            };
            let Some(resolved) = resolve_long_option(name, long_values) else {
                if cmd == "install"
                    && resolve_long_option(name, INSTALL_LONG_DIRECTORY_CANDIDATES)
                        == Some("--directory")
                {
                    creates_directories = true;
                }
                continue;
            };
            (resolved.to_owned(), attached)
        } else {
            let mut found = None;
            for (offset, flag) in part.chars().skip(1).enumerate() {
                if short_values.contains(flag) {
                    let rest = chars_from(part, offset + 2);
                    found = Some((
                        format!("-{flag}"),
                        (!rest.is_empty()).then(|| rest.to_owned()),
                    ));
                    break;
                }
                if cmd == "install" && flag == 'd' {
                    creates_directories = true;
                }
            }
            let Some(found) = found else {
                continue;
            };
            found
        };
        let value = match value {
            Some(value) => value,
            None => {
                let value = parts.get(index).cloned().unwrap_or_default();
                index += 1;
                value
            }
        };
        if matches!(option.as_str(), "-t" | "--target-directory") && cmd != "touch" {
            target_directory = Some(value);
        }
    }
    (operands, target_directory, creates_directories)
}

/// Name copied destinations and, for moves, the removed source paths.
pub(crate) fn file_transfer_paths<B: NodeCheckoutBackend>(
    cmd: &str,
    parts: &[String],
    cwd: Option<&str>,
    base_cwd: Option<&Path>,
    reads: &mut CheckoutReads<'_, B>,
) -> Result<Vec<String>, CheckoutReadError> {
    let (operands, target_directory, creates_directories) = file_command_operands(cmd, parts);
    if creates_directories {
        return Ok(rebase_shell_paths(&operands, cwd));
    }
    let target_given = target_directory.is_some();
    let (sources, destination) = match (target_directory, operands.split_last()) {
        (Some(target), _) => (operands.clone(), target),
        (None, Some((last, rest))) if !rest.is_empty() => (rest.to_vec(), last.clone()),
        _ => return Ok(Vec::new()),
    };
    let directory_operand = matches!(destination.as_str(), "." | "..");
    let destination = rebase_shell_path(&destination, cwd);
    let probe = match base_cwd.and_then(Path::to_str) {
        Some(base) if !destination.starts_with('/') => pure_path(&join(base, &destination)),
        _ => pure_path(&destination),
    };
    let probe_absolute = probe.starts_with('/');
    let mut directory_destination = destination.clone();
    if matches!(destination.as_str(), "." | "..") {
        if !probe_absolute {
            return Ok(Vec::new());
        }
        directory_destination = normpath(&probe);
    }
    let no_target_directory = parts
        .iter()
        .any(|part| part == "-T" || part == "--no-target-directory");
    let is_directory = !no_target_directory
        && (target_given
            || directory_operand
            || destination.ends_with('/')
            || (probe_absolute && reads.is_dir(Path::new(&probe))?));
    // BSD cp copies a trailing-slash source's contents directly into the destination.
    // A dynamic basename is likewise covered only by the whole destination directory.
    let destinations: Vec<String> = if is_directory {
        sources
            .iter()
            .map(|source| {
                let name = basename(source);
                if source.ends_with('/')
                    || name.starts_with('~')
                    || contains_unexpanded_shell_reference(name)
                    || name.contains(['*', '?', '[', '{'])
                {
                    directory_destination.clone()
                } else {
                    join(&destination, name)
                }
            })
            .collect()
    } else {
        vec![destination]
    };
    let paths = if cmd == "mv" {
        let mut paths = rebase_shell_paths(&sources, cwd);
        paths.extend(destinations);
        paths
    } else {
        destinations
    };
    Ok(unique(
        paths
            .iter()
            .filter(|path| looks_path_target(path))
            .map(|path| path.strip_prefix("./").unwrap_or(path).to_owned()),
    ))
}

/// Path operands from a simple `truncate` command.
pub(crate) fn truncate_positional_paths(parts: &[String]) -> Vec<String> {
    let mut positional: Vec<(&str, bool)> = Vec::new();
    let mut skip_next = false;
    for (index, part) in parts.iter().enumerate().skip(1) {
        let part = part.as_str();
        if skip_next {
            skip_next = false;
            continue;
        }
        if part == "--" {
            positional.extend(parts[index + 1..].iter().map(|word| (word.as_str(), true)));
            break;
        }
        if control_word(part) || part.is_empty() {
            continue;
        }
        if matches!(part, "-s" | "--size" | "-r" | "--reference") {
            skip_next = true;
            continue;
        }
        if part.starts_with('-') {
            continue;
        }
        positional.push((part, false));
    }
    positional
        .into_iter()
        .filter(|&(candidate, after_options)| {
            looks_path_target(candidate)
                || (after_options
                    && !candidate.is_empty()
                    && !control_word(candidate)
                    && candidate != "-")
        })
        .map(|(candidate, _)| candidate.to_owned())
        .collect()
}

/// Whether curl writes a file, and the output paths it names.
pub(crate) fn curl_output_paths(parts: &[String]) -> (bool, Vec<String>) {
    let mut output_dir: Option<&str> = None;
    for (index, part) in parts.iter().enumerate().skip(1) {
        if part == "--output-dir" && index + 1 < parts.len() {
            output_dir = Some(&parts[index + 1]);
        } else if let Some(value) = part.strip_prefix("--output-dir=") {
            output_dir = Some(value);
        }
    }
    let output_dir = output_dir.filter(|dir| !dir.is_empty());
    let mut paths: Vec<String> = Vec::new();
    let mut writes_file = false;
    let mut unknown_output = false;
    let mut index = 1;
    while index < parts.len() {
        let part = parts[index].as_str();
        let mut output: Option<String> = None;
        let mut short_config = false;
        let mut short_remote_name = false;
        if matches!(part, "-o" | "--output") {
            let Some(value) = parts.get(index + 1) else {
                return (true, Vec::new());
            };
            output = Some(value.clone());
            index += 1;
        } else if let Some(value) = part.strip_prefix("--output=") {
            output = Some(value.to_owned());
        } else if part.starts_with('-') && !part.starts_with("--") {
            for (offset, letter) in part.chars().skip(1).enumerate() {
                if letter == 'o' {
                    let mut value = chars_from(part, offset + 2).to_owned();
                    if value.is_empty() {
                        let Some(next) = parts.get(index + 1) else {
                            return (true, Vec::new());
                        };
                        value = next.clone();
                        index += 1;
                    }
                    output = Some(value);
                    break;
                }
                if letter == 'O' {
                    short_remote_name = true;
                } else if letter == 'K' {
                    short_config = true;
                    break;
                } else if CURL_SHORT_OPTIONS_WITH_VALUES.contains(letter) {
                    break;
                }
            }
        }
        if let Some(mut output) = output.filter(|output| output != "-") {
            writes_file = true;
            if let Some(dir) = output_dir
                && !output.starts_with('/')
            {
                output = join(dir, &output);
            }
            if !paths.contains(&output) {
                paths.push(output);
            }
        }
        if short_config || matches!(part, "-K" | "--config") || part.starts_with("--config=") {
            unknown_output = true;
        }
        if short_remote_name || matches!(part, "-O" | "--remote-name" | "--remote-name-all") {
            writes_file = true;
            match output_dir {
                Some(dir) => {
                    if !paths.iter().any(|path| path == dir) {
                        paths.push(dir.to_owned());
                    }
                }
                None => unknown_output = true,
            }
        }
        index += 1;
    }
    (
        writes_file || unknown_output,
        if unknown_output { Vec::new() } else { paths },
    )
}

/// Search options that take a separate value, for `cmd`.
pub(crate) fn search_value_options(cmd: &str) -> BTreeSet<String> {
    let mut options: BTreeSet<String> = SEARCH_OPTIONS_WITH_VALUES
        .iter()
        .map(|&option| option.to_owned())
        .collect();
    match cmd {
        "rg" => options.extend(RG_VALUE_OPTIONS.iter().map(|&option| option.to_owned())),
        "git" => options.extend(
            GIT_SEARCH_VALUE_OPTIONS
                .iter()
                .map(|&option| option.to_owned()),
        ),
        "grep" => {
            options.extend(GREP_VALUE_OPTIONS.iter().map(|&option| option.to_owned()));
            options.extend(
                (4..="--directories".len()).map(|length| "--directories"[..length].to_owned()),
            );
        }
        _ => {}
    }
    options
}

/// Find an `-e`/`-f` option using the same consuming grammar as positional parsing.
pub(crate) fn search_has_pattern_option(parts: &[String], start: usize, cmd: &str) -> bool {
    let option_args = search_value_options(cmd);
    let mut arguments = parts.get(start..).unwrap_or_default().iter();
    while let Some(part) = arguments.next() {
        let part = part.as_str();
        if part == "--" {
            break;
        }
        if matches!(part, "--regexp" | "--file")
            || part.starts_with("--regexp=")
            || part.starts_with("--file=")
        {
            return true;
        }
        if part.starts_with("--") {
            if option_args.contains(part) {
                arguments.next();
            }
        } else if part.starts_with('-') {
            let count = part.chars().count();
            for (offset, letter) in part.chars().skip(1).enumerate() {
                if option_args.contains(&format!("-{letter}")) {
                    if "ef".contains(letter) {
                        return true;
                    }
                    if offset + 1 == count - 1 {
                        arguments.next();
                    }
                    break;
                }
            }
        }
    }
    false
}

/// Positional operands after `start`, skipping options and their values.
///
/// `option_args` defaults to the search options for `cmd`; `long_options`, when given,
/// collects every long option with its value, in order.
pub(crate) fn shell_positional_args_after(
    parts: &[String],
    start: usize,
    cmd: &str,
    option_args: Option<&BTreeSet<String>>,
    mut long_options: Option<&mut Vec<(String, Option<String>)>>,
) -> Vec<String> {
    let defaults;
    let option_args = match option_args {
        Some(options) => options,
        None => {
            defaults = search_value_options(cmd);
            &defaults
        }
    };
    let mut positional = Vec::new();
    let mut skip_next = false;
    let mut pending_option = String::new();
    let mut after_options = false;
    for part in parts.get(start..).unwrap_or_default() {
        let part = part.as_str();
        if skip_next {
            if let Some(options) = long_options.as_deref_mut()
                && pending_option.starts_with("--")
            {
                options.push((pending_option.clone(), Some(part.to_owned())));
            }
            skip_next = false;
            continue;
        }
        if control_word(part) || part.is_empty() {
            continue;
        }
        if !after_options && part == "--" {
            after_options = true;
            continue;
        }
        if !after_options && option_args.contains(part) {
            skip_next = true;
            pending_option = part.to_owned();
            continue;
        }
        if !after_options && part.starts_with("--") && part.contains('=') {
            if let Some(options) = long_options.as_deref_mut()
                && let Some((option, value)) = part.split_once('=')
            {
                options.push((option.to_owned(), Some(value.to_owned())));
            }
            continue;
        }
        if !after_options && part.starts_with('-') && part != "-" {
            if part.starts_with("--") {
                if let Some(options) = long_options.as_deref_mut() {
                    options.push((part.to_owned(), None));
                }
            } else {
                let count = part.chars().count();
                for (offset, letter) in part.chars().skip(1).enumerate() {
                    let option = format!("-{letter}");
                    if option_args.contains(&option) {
                        skip_next = offset + 1 == count - 1;
                        pending_option = option;
                        break;
                    }
                }
            }
            continue;
        }
        positional.push(part.to_owned());
    }
    positional
}

/// The active executable from rg's ordered preprocessor options.
pub(crate) fn rg_preprocessor(parts: &[String]) -> Option<String> {
    let mut options = Vec::new();
    shell_positional_args_after(parts, 1, "rg", None, Some(&mut options));
    let mut preprocessor = None;
    for (option, value) in options {
        match option.as_str() {
            "--pre" => preprocessor = value.filter(|value| !value.is_empty()),
            "--no-pre" => preprocessor = None,
            _ => {}
        }
    }
    preprocessor
}

/// Whether a find invocation may mutate matched paths.
pub(crate) fn find_has_mutation_predicate(parts: &[String]) -> bool {
    let mut index = 1;
    while index < parts.len() {
        let part = parts[index].as_str();
        if !FIND_MUTATION_PREDICATES.contains(&part) {
            index += 1;
            continue;
        }
        if part != "-exec" || parts.get(index + 1).map(String::as_str) != Some("stat") {
            return true;
        }
        let end = (index + 2..parts.len())
            .find(|&offset| parts[offset] == "+" && parts[offset - 1] == "{}");
        let Some(end) = end else {
            return true;
        };
        if parts[index + 2..end]
            .iter()
            .any(|argument| contains_unexpanded_shell_reference(argument))
        {
            return true;
        }
        index = end + 1;
    }
    false
}

/// Whether git grep names a revision before its path separator.
fn git_grep_is_revision_scoped(parts: &[String]) -> bool {
    let before_paths = match parts.iter().position(|part| part == "--") {
        Some(separator) => &parts[..separator],
        None => parts,
    };
    let pattern_from_option = search_has_pattern_option(before_paths, 2, "git");
    let positional = shell_positional_args_after(before_paths, 2, "git", None, None);
    if pattern_from_option {
        !positional.is_empty()
    } else {
        positional.len() > 1
    }
}

/// Recognize grep recursion flags without treating option operands as flags.
pub(crate) fn grep_is_recursive(parts: &[String]) -> bool {
    let mut recursive = false;
    let mut arguments = parts.get(1..).unwrap_or_default().iter();
    while let Some(part) = arguments.next() {
        let part = part.as_str();
        if part == "--" {
            break;
        }
        if matches!(part, "--recursive" | "--dereference-recursive") {
            recursive = true;
            continue;
        }
        if grep_directory_option(part.split('=').next().unwrap_or(part)) {
            let directories = match part.split_once('=') {
                Some((_, value)) => Some(value),
                None => arguments.next().map(String::as_str),
            };
            recursive = directories == Some("recurse");
            continue;
        }
        if part.starts_with("--") {
            if matches!(
                part,
                "--regexp"
                    | "--file"
                    | "--max-count"
                    | "--after-context"
                    | "--before-context"
                    | "--context"
                    | "--devices"
                    | "--binary-files"
                    | "--label"
                    | "--include"
                    | "--exclude"
                    | "--exclude-from"
                    | "--exclude-dir"
                    | "--group-separator"
            ) {
                arguments.next();
            }
            continue;
        }
        if !part.starts_with('-') {
            continue;
        }
        for (offset, letter) in part.chars().skip(1).enumerate() {
            if "rR".contains(letter) {
                recursive = true;
            }
            if "efmABCdD".contains(letter) {
                let attached = chars_from(part, offset + 2);
                let argument = if attached.is_empty() {
                    arguments.next().map(String::as_str)
                } else {
                    Some(attached)
                };
                if letter == 'd' {
                    recursive = argument == Some("recurse");
                }
                break;
            }
        }
    }
    recursive
}

/// Path operands of rg, grep, git grep and find.
pub(crate) fn search_command_paths(cmd: &str, parts: &[String]) -> Vec<String> {
    let is_path_operand = |candidate: &str| {
        looks_path_target(candidate) || contains_unexpanded_shell_reference(candidate)
    };
    let keep = |candidates: &[String]| -> Vec<String> {
        candidates
            .iter()
            .filter(|path| is_path_operand(path))
            .cloned()
            .collect()
    };
    match cmd {
        "rg" | "grep" => {
            let positional = shell_positional_args_after(parts, 1, cmd, None, None);
            let pattern_from_option = search_has_pattern_option(parts, 1, cmd);
            let lists_files = cmd == "rg" && parts.iter().skip(1).any(|part| part == "--files");
            if pattern_from_option || lists_files {
                keep(&positional)
            } else {
                keep(positional.get(1..).unwrap_or_default())
            }
        }
        "git" => {
            if parts.get(1).map(String::as_str) != Some("grep") {
                return Vec::new();
            }
            if let Some(separator) = parts.iter().position(|part| part == "--") {
                return keep(&parts[separator + 1..]);
            }
            if git_grep_is_revision_scoped(parts) {
                return Vec::new();
            }
            let positional = shell_positional_args_after(parts, 2, cmd, None, None);
            keep(positional.get(1..).unwrap_or_default())
        }
        "find" => {
            let mut paths = Vec::new();
            for part in parts.iter().skip(1) {
                let part = part.as_str();
                if part == "--" || control_word(part) || part.is_empty() {
                    continue;
                }
                if part.starts_with('-') || matches!(part, "!" | "(" | ")") {
                    break;
                }
                if is_path_operand(part) {
                    paths.push(part.to_owned());
                }
            }
            paths
        }
        _ => Vec::new(),
    }
}
