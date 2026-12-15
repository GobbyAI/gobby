//! Archive extraction destinations (`_normalization_archives.py`).

use super::operands::{shell_positional_args_after, tar_extract_paths};
use super::paths::{rebase_shell_paths, unique};
use super::segments::{SegmentKind, ShellSegmentMetadata};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

const UNRESOLVED: &str = "$UNRESOLVED";
const DITTO_VALUE_OPTIONS: &[&str] = &[
    "--arch",
    "--bom",
    "--lang",
    "--outBom",
    "--zlibCompressionLevel",
    "--keepBinariesList",
    "--keepBinariesPattern",
];
const DITTO_KNOWN_LONG_FLAGS: &[&str] = &[
    "--keepParent",
    "--rsrc",
    "--norsrc",
    "--extattr",
    "--noextattr",
    "--qtn",
    "--noqtn",
    "--acl",
    "--noacl",
    "--sequesterRsrc",
    "--password",
    "--hfsCompression",
    "--nohfsCompression",
    "--preserveHFSCompression",
    "--nopreserveHFSCompression",
    "--nocache",
    "--nonAtomicCopies",
    "--segmentLargeFiles",
    "--persistRootless",
    "--nopersistRootless",
    "--clone",
    "--noclone",
];
const CPIO_PAX_JAR_LONG_VALUES: &[&str] = &[
    "--file",
    "--format",
    "--message",
    "--owner",
    "--pattern-file",
    "--block-size",
    "--io-size",
    "--rsh-command",
    "--directory",
    "--dir",
    "--manifest",
    "--main-class",
    "--module-version",
];

/// How `archive_options` reads one command's switches.
pub(crate) struct ArchiveGrammar<'a> {
    pub(crate) short_values: &'a str,
    pub(crate) long_values: &'a [&'a str],
    pub(crate) directory_options: &'a [&'a str],
    pub(crate) old_style: bool,
}

/// Keep option operands out of mode flags and destination switches.
pub(crate) fn archive_options(
    parts: &[String],
    grammar: &ArchiveGrammar<'_>,
) -> (BTreeSet<String>, Vec<String>) {
    let mut flags = BTreeSet::new();
    let mut directories = Vec::new();
    let mut index = 1;
    while index < parts.len() {
        let word = parts[index].as_str();
        if word == "--" {
            break;
        }
        if word.starts_with("--") {
            let (option, attached) = match word.split_once('=') {
                Some((option, value)) => (option, Some(value)),
                None => (word, None),
            };
            flags.insert(option.to_owned());
            if grammar.long_values.contains(&option) {
                let value = match attached {
                    Some(value) => value.to_owned(),
                    None => {
                        index += 1;
                        parts
                            .get(index)
                            .map_or(UNRESOLVED, String::as_str)
                            .to_owned()
                    }
                };
                if grammar.directory_options.contains(&option) {
                    directories.push(value);
                }
            }
        } else if word.starts_with('-') || (grammar.old_style && index == 1) {
            let old_options = grammar.old_style && index == 1 && !word.starts_with('-');
            let options: Vec<char> = if old_options {
                word.chars().collect()
            } else {
                word.chars().skip(1).collect()
            };
            for (offset, option) in options.iter().enumerate() {
                flags.insert(option.to_string());
                if !grammar.short_values.contains(*option) {
                    continue;
                }
                let mut value: String = if old_options {
                    String::new()
                } else {
                    options[offset + 1..].iter().collect()
                };
                if value.is_empty() {
                    index += 1;
                    value = parts
                        .get(index)
                        .map_or(UNRESOLVED, String::as_str)
                        .to_owned();
                }
                if grammar
                    .directory_options
                    .contains(&option.to_string().as_str())
                {
                    directories.push(value);
                }
                if !old_options {
                    break;
                }
            }
        }
        index += 1;
    }
    (flags, directories)
}

fn unzip_grammar() -> ArchiveGrammar<'static> {
    ArchiveGrammar {
        short_values: "dP",
        long_values: &[],
        directory_options: &["d"],
        old_style: false,
    }
}

pub(crate) fn unzip_destination(parts: &[String], cwd: Option<&str>) -> Option<Vec<String>> {
    let (flags, directories) = archive_options(parts, &unzip_grammar());
    if "Zlptvczh"
        .chars()
        .any(|flag| flags.contains(&flag.to_string()))
    {
        return None;
    }
    if directories.is_empty() {
        Some(rebase_shell_paths(&["."], cwd))
    } else {
        Some(rebase_shell_paths(&directories, cwd))
    }
}

/// Python `str.casefold`, as far as the comparisons here can tell: every result is
/// compared to an ASCII spelling, by equality or prefix. Casefolding differs from
/// lowercasing only for the characters below where its result holds ASCII; any other
/// difference yields non-ASCII text, which fails those comparisons either way.
fn fold(word: &str) -> String {
    let mut folded = String::with_capacity(word.len());
    for ch in word.chars() {
        match ch {
            'ß' | 'ẞ' => folded.push_str("ss"),
            'ŉ' => folded.push_str("ʼn"),
            'ſ' => folded.push('s'),
            'ǰ' => folded.push_str("j\u{30c}"),
            'ẖ' => folded.push_str("h\u{331}"),
            'ẗ' => folded.push_str("t\u{308}"),
            'ẘ' => folded.push_str("w\u{30a}"),
            'ẙ' => folded.push_str("y\u{30a}"),
            'ẚ' => folded.push_str("aʾ"),
            'ﬀ' => folded.push_str("ff"),
            'ﬁ' => folded.push_str("fi"),
            'ﬂ' => folded.push_str("fl"),
            'ﬃ' => folded.push_str("ffi"),
            'ﬄ' => folded.push_str("ffl"),
            'ﬅ' | 'ﬆ' => folded.push_str("st"),
            _ => folded.extend(ch.to_lowercase()),
        }
    }
    folded
}

pub(crate) fn option_directories(
    parts: &[String],
    cwd: Option<&str>,
    short: &str,
    long: &str,
) -> Vec<String> {
    let mut directories = Vec::new();
    let mut index = 1;
    let short_length = short.chars().count();
    while index < parts.len() {
        let word = parts[index].as_str();
        if word == "--" {
            break;
        }
        let option = fold(word);
        if option == short || option == long {
            index += 1;
            directories.push(
                parts
                    .get(index)
                    .map_or(UNRESOLVED, String::as_str)
                    .to_owned(),
            );
        } else if option.starts_with(&format!("{long}=")) {
            directories.push(
                word.split_once('=')
                    .map_or("", |(_, value)| value)
                    .to_owned(),
            );
        } else if option.starts_with(short) && word.chars().count() > short_length {
            directories.push(word.chars().skip(short_length).collect());
        }
        index += 1;
    }
    rebase_shell_paths(&directories, cwd)
}

fn options_before_separator(parts: &[String]) -> &[String] {
    let options = parts.get(1..).unwrap_or_default();
    match options.iter().position(|word| word == "--") {
        Some(separator) => &options[..separator],
        None => options,
    }
}

pub(crate) fn other_archive_destinations(
    cmd: &str,
    parts: &[String],
    cwd: Option<&str>,
) -> Option<Vec<String>> {
    match cmd {
        "unzip" => unzip_destination(parts, cwd),
        "7z" | "7za" | "7zz" | "7zr" | "unrar" | "rar" => {
            let operation = parts
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, word)| !word.starts_with('-'))
                .map(|(index, _)| index)?;
            if !matches!(fold(&parts[operation]).as_str(), "x" | "e") {
                return None;
            }
            if matches!(cmd, "unrar" | "rar") {
                let output_directories =
                    option_directories(parts, cwd, "-op", "--output-directory");
                let operands: Vec<&String> = parts[operation + 1..]
                    .iter()
                    .filter(|word| !word.starts_with('-'))
                    .collect();
                if !output_directories.is_empty() {
                    // Do not guess how a second positional target combines with -op.
                    return Some(if operands.len() == 1 {
                        output_directories
                    } else {
                        vec![UNRESOLVED.to_owned()]
                    });
                }
                // An optional trailing destination is otherwise ambiguous with a member selector.
                let trailing = operands.last().filter(|_| operands.len() > 1);
                let mut paths: Vec<&str> = match trailing {
                    Some(last) if last.ends_with('/') => vec![last.as_str()],
                    _ => vec!["."],
                };
                if let Some(last) = trailing
                    && !last.ends_with('/')
                {
                    paths.push(last);
                }
                return Some(rebase_shell_paths(&paths, cwd));
            }
            if options_before_separator(parts)
                .iter()
                .any(|word| word == "-so")
            {
                return None;
            }
            let directories = option_directories(parts, cwd, "-o", "--output-directory");
            Some(if directories.is_empty() {
                rebase_shell_paths(&["."], cwd)
            } else {
                directories
            })
        }
        "cpio" | "pax" | "jar" => {
            let grammar = ArchiveGrammar {
                short_values: match cmd {
                    "cpio" => "EFHMRIOCD",
                    "pax" => "bfopsxUGT",
                    _ => "fCm",
                },
                long_values: CPIO_PAX_JAR_LONG_VALUES,
                directory_options: match cmd {
                    "cpio" => &["D", "--directory"],
                    "jar" => &["C", "--dir"],
                    _ => &[],
                },
                old_style: cmd == "jar",
            };
            let (flags, directories) = archive_options(parts, &grammar);
            let has = |flag: &str| flags.contains(flag);
            let with_default = |directories: Vec<String>| {
                if directories.is_empty() {
                    rebase_shell_paths(&["."], cwd)
                } else {
                    rebase_shell_paths(&directories, cwd)
                }
            };
            match cmd {
                "cpio" => {
                    if !(has("i") || has("--extract"))
                        || has("t")
                        || has("--list")
                        || has("--to-stdout")
                    {
                        return None;
                    }
                    Some(with_default(directories))
                }
                "pax" => (has("r") && !has("w")).then(|| rebase_shell_paths(&["."], cwd)),
                _ => (has("x") || has("--extract")).then(|| with_default(directories)),
            }
        }
        _ => None,
    }
}

fn tree_write_cwds(paths: &[String], cwd: Option<&str>) -> Value {
    let mut cwds = Map::new();
    if let Some(cwd) = cwd.filter(|cwd| !cwd.is_empty()) {
        for path in paths {
            cwds.insert(path.clone(), json!([cwd]));
        }
    }
    Value::Object(cwds)
}

fn write_metadata(paths: Vec<String>, extra: Map<String, Value>) -> ShellSegmentMetadata {
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.write_paths = paths.clone();
    metadata.paths = paths;
    metadata.repo_mutation = true;
    metadata.extra = Some(extra);
    metadata
}

pub(crate) fn classify_ditto_command(parts: &[String], cwd: Option<&str>) -> ShellSegmentMetadata {
    let (flags, outputs) = archive_options(
        parts,
        &ArchiveGrammar {
            short_values: "",
            long_values: DITTO_VALUE_OPTIONS,
            directory_options: &["--outBom", "--keepBinariesList"],
            old_style: false,
        },
    );
    if flags.contains("h") || flags.contains("--help") {
        let mut metadata = ShellSegmentMetadata::new(SegmentKind::Execute);
        metadata.read_only = Some(true);
        return metadata;
    }
    let value_options: BTreeSet<String> = DITTO_VALUE_OPTIONS
        .iter()
        .map(|&option| option.to_owned())
        .collect();
    let operands = shell_positional_args_after(parts, 1, "", Some(&value_options), None);
    let destination: Vec<&str> = match operands.split_last() {
        Some((last, rest)) if !rest.is_empty() => vec![last.as_str()],
        _ => vec![UNRESOLVED],
    };
    let destinations = rebase_shell_paths(&destination, cwd);
    let paths = unique(
        destinations
            .iter()
            .cloned()
            .chain(rebase_shell_paths(&outputs, cwd)),
    );
    // Copy mode can copy a directory; extraction restores unknown archive members.
    let tree_paths = if !flags.contains("c") || flags.contains("x") {
        destinations
    } else {
        Vec::new()
    };
    let known = |flag: &String| {
        (flag.chars().count() == 1 && "hvVXcxzjk".contains(flag.as_str()))
            || DITTO_VALUE_OPTIONS.contains(&flag.as_str())
            || DITTO_KNOWN_LONG_FLAGS.contains(&flag.as_str())
    };
    // Unknown switches (including --keepBinaries) can add destinations not proved here.
    let unknown =
        flags.iter().any(|flag| !known(flag)) || (flags.contains("c") && flags.contains("x"));
    let mut extra = Map::new();
    extra.insert("canonical_tree_write_paths".into(), json!(tree_paths));
    extra.insert(
        "canonical_tree_write_cwds".into(),
        tree_write_cwds(&tree_paths, cwd),
    );
    extra.insert(
        "canonical_tree_write_scope_unknown".into(),
        Value::Bool(unknown),
    );
    extra.insert(
        "_canonical_repo_mutation_scope_unknown".into(),
        Value::Bool(unknown),
    );
    write_metadata(paths, extra)
}

pub(crate) fn classify_archive_command(
    cmd: &str,
    parts: &[String],
    cwd: Option<&str>,
) -> Option<ShellSegmentMetadata> {
    let (paths, unknown) = if matches!(cmd, "tar" | "bsdtar" | "gtar") {
        let (extracts, paths, unknown) = tar_extract_paths(parts, cwd);
        if !extracts {
            return None;
        }
        (paths, unknown)
    } else {
        let paths = other_archive_destinations(cmd, parts, cwd)?;
        let options = options_before_separator(parts);
        // cpio and pax can restore absolute member names regardless of cwd; their
        // option spelling alone does not prove arbitrary archive contents confined.
        let unknown = match cmd {
            "unzip" => archive_options(parts, &unzip_grammar()).0.contains(":"),
            "7z" | "7za" | "7zz" | "7zr" => {
                options.iter().any(|word| fold(word).starts_with("-spf"))
            }
            "unrar" | "rar" => options.iter().any(|word| fold(word).starts_with("-ep3")),
            _ => matches!(cmd, "cpio" | "pax"),
        };
        (paths, unknown)
    };
    let mut extra = Map::new();
    extra.insert("canonical_tree_write_paths".into(), json!(paths));
    extra.insert(
        "canonical_tree_write_cwds".into(),
        tree_write_cwds(&paths, cwd),
    );
    if unknown {
        extra.insert(
            "_canonical_repo_mutation_scope_unknown".into(),
            Value::Bool(true),
        );
        extra.insert(
            "canonical_tree_write_scope_unknown".into(),
            Value::Bool(true),
        );
    }
    Some(write_metadata(paths, extra))
}
