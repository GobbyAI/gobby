//! Literal sed option and operand parsing, independent of file access (`_sed_arguments.py`).

use super::super::commands::raw_shell_word_is_literal;
use super::super::pyre::py_str_isdigit;
use super::super::shell::contains_unexpanded_shell_reference;
use super::expansion::expand_sed_program;
use std::collections::BTreeMap;

const LONG_OPTIONS: [&str; 15] = [
    "--expression",
    "--file",
    "--in-place",
    "--line-length",
    "--quiet",
    "--silent",
    "--debug",
    "--follow-symlinks",
    "--help",
    "--posix",
    "--regexp-extended",
    "--sandbox",
    "--separate",
    "--unbuffered",
    "--version",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SedOperands {
    pub(crate) inputs: Vec<String>,
    pub(crate) script_files: Vec<String>,
    pub(crate) programs: Vec<String>,
    pub(crate) unresolved: bool,
    pub(crate) inplace: bool,
    /// A program came from expanding bound or arithmetic values, so its text is trusted
    /// for write commands but not for scope or line windows.
    pub(crate) expanded: bool,
}

struct Parser<'a> {
    parts: &'a [String],
    raw_parts: Option<&'a [String]>,
    bindings: &'a BTreeMap<String, String>,
    programs: Vec<String>,
    expanded: bool,
}

impl Parser<'_> {
    fn unresolved(&self, value: &str, source_index: usize) -> bool {
        contains_unexpanded_shell_reference(value)
            && !self
                .raw_parts
                .and_then(|raw| raw.get(source_index))
                .is_some_and(|raw| raw_shell_word_is_literal(raw))
    }

    /// Record the program sed receives; true when it stays unresolved.
    fn add_program(&mut self, value: &str, source_index: usize) -> bool {
        if !self.unresolved(value, source_index) {
            self.programs.push(value.to_owned());
            return false;
        }
        // An attached value (`-e"$p"`) shares its raw word with the option.
        let expansion = match self.raw_parts {
            Some(raw) if self.parts[source_index] == value => raw
                .get(source_index)
                .and_then(|raw| expand_sed_program(raw, self.bindings)),
            _ => None,
        };
        let resolved = expansion.is_some();
        self.programs
            .push(expansion.map_or_else(|| value.to_owned(), |(program, _)| program));
        self.expanded |= resolved;
        !resolved
    }
}

/// Separate sed's program and script files from its input file operands.
///
/// `bindings` are the literal values of the command's leading bare assignments.
pub(crate) fn sed_file_operands(
    parts: &[String],
    raw_parts: Option<&[String]>,
    bindings: &BTreeMap<String, String>,
    bsd_inplace_suffix: bool,
) -> SedOperands {
    let mut parser = Parser {
        parts,
        raw_parts,
        bindings,
        programs: Vec::new(),
        expanded: false,
    };
    let mut positional: Vec<(String, usize)> = Vec::new();
    let mut script_files = Vec::new();
    let mut explicit_script = false;
    let mut unresolved_script = false;
    let mut inplace = false;
    let mut after_options = false;
    let mut index = 1;
    while index < parts.len() {
        let mut source_index = index;
        let word = parts[index].as_str();
        index += 1;
        if !after_options && word == "--" {
            after_options = true;
            continue;
        }
        if !after_options && word.starts_with("--") {
            let (mut option, equals, mut value) = match word.split_once('=') {
                Some((option, value)) => (option, true, value.to_owned()),
                None => (word, false, String::new()),
            };
            let matches: Vec<&str> = LONG_OPTIONS
                .iter()
                .copied()
                .filter(|candidate| candidate.starts_with(option))
                .collect();
            if let [only] = matches.as_slice() {
                option = only;
            }
            inplace |= option == "--in-place";
            if matches!(option, "--expression" | "--file" | "--line-length") {
                if !equals && index < parts.len() {
                    source_index = index;
                    value = parts[index].clone();
                    index += 1;
                }
                if option != "--line-length" {
                    explicit_script = true;
                    if option == "--expression" {
                        unresolved_script |= parser.add_program(&value, source_index);
                        continue;
                    }
                    unresolved_script |= parser.unresolved(&value, source_index);
                    if option == "--file" && !value.is_empty() {
                        script_files.push(value);
                    }
                }
            }
            continue;
        }
        if !after_options && word.starts_with('-') && word != "-" {
            let letters: Vec<char> = word.chars().collect();
            for offset in 1..letters.len() {
                let option = letters[offset];
                let rest: String = letters[offset + 1..].iter().collect();
                if option == 'l' {
                    if py_str_isdigit(&rest) {
                        break;
                    }
                    if rest.is_empty() && parts.get(index).is_some_and(|next| py_str_isdigit(next))
                    {
                        index += 1;
                        break;
                    }
                    continue;
                }
                if option == 'e' || option == 'f' {
                    let mut value = rest;
                    if value.is_empty() && index < parts.len() {
                        source_index = index;
                        value = parts[index].clone();
                        index += 1;
                    }
                    explicit_script = true;
                    if option == 'e' {
                        unresolved_script |= parser.add_program(&value, source_index);
                        break;
                    }
                    unresolved_script |= parser.unresolved(&value, source_index);
                    if !value.is_empty() {
                        script_files.push(value);
                    }
                    break;
                }
                if option == 'i' || option == 'I' {
                    inplace = true;
                    // GNU -i has an attached optional suffix; BSD consumes the next word.
                    if offset == letters.len() - 1
                        && let Some(next) = parts.get(index)
                        && (bsd_inplace_suffix
                            || option == 'I'
                            || next.is_empty()
                            || next.starts_with('.'))
                    {
                        index += 1;
                    }
                    break;
                }
            }
            continue;
        }
        positional.push((word.to_owned(), source_index));
    }
    if !explicit_script && let Some((program, source_index)) = positional.first() {
        unresolved_script |= parser.add_program(program, *source_index);
    }
    let skip = usize::from(!explicit_script);
    SedOperands {
        inputs: positional
            .into_iter()
            .skip(skip)
            .map(|(word, _)| word)
            .collect(),
        script_files,
        programs: parser.programs,
        unresolved: unresolved_script,
        inplace,
        expanded: parser.expanded,
    }
}
