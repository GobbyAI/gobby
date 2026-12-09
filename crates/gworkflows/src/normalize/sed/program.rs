//! Bounded, conservative extraction of sed program write destinations (`_sed_program.py`).

use super::super::paths::unique;
use super::super::pyre::{py_isdigit, py_isspace};

fn bracket_end(program: &[char], start: usize) -> Option<usize> {
    let mut index = start + 1;
    if program.get(index) == Some(&'^') {
        index += 1;
    }
    if program.get(index) == Some(&']') {
        index += 1;
    }
    while index < program.len() {
        match program[index] {
            '\\' => index += 2,
            ']' => return Some(index + 1),
            '[' if matches!(program.get(index + 1), Some(':' | '=' | '.')) => {
                let class = program[index + 1];
                index = (index + 2..program.len().saturating_sub(1))
                    .find(|&at| program[at] == class && program[at + 1] == ']')?
                    + 2;
            }
            _ => index += 1,
        }
    }
    None
}

fn delimited_end(
    program: &[char],
    start: usize,
    delimiter: char,
    regex_brackets: bool,
) -> Option<usize> {
    let mut index = start;
    while index < program.len() {
        if program[index] == '\\' {
            index += 2;
        } else if program[index] == delimiter {
            return Some(index + 1);
        } else if regex_brackets && program[index] == '[' {
            index = bracket_end(program, index)?;
        } else {
            index += 1;
        }
    }
    None
}

fn line_number_char(ch: char) -> bool {
    py_isdigit(ch) || matches!(ch, '+' | '~')
}

fn address_end(program: &[char], start: usize, regex_brackets: bool) -> Option<usize> {
    let mut index = start;
    let Some(&first) = program.get(index) else {
        return Some(index);
    };
    if line_number_char(first) {
        while program.get(index).is_some_and(|&ch| line_number_char(ch)) {
            index += 1;
        }
        return Some(index);
    }
    if first == '$' {
        return Some(index + 1);
    }
    if first == '/' || first == '\\' {
        if first == '\\' {
            index += 1;
            if index >= program.len() {
                return None;
            }
        }
        let mut end = delimited_end(program, index + 1, program[index], regex_brackets)?;
        while matches!(program.get(end), Some('I' | 'M')) {
            end += 1;
        }
        return Some(end);
    }
    Some(index)
}

fn line_end(program: &[char], start: usize) -> usize {
    (start..program.len())
        .find(|&index| program[index] == '\n')
        .unwrap_or(program.len())
}

fn text(program: &[char], start: usize, end: usize) -> String {
    program[start.min(end)..end].iter().collect()
}

fn skip(program: &[char], index: &mut usize, set: &str) {
    while program.get(*index).is_some_and(|ch| set.contains(*ch)) {
        *index += 1;
    }
}

/// Destinations and whether any program behavior remains unproven.
///
/// File arguments consume the rest of their line, including semicolons. Ambiguous
/// grammar and executable `e` commands fail closed, unless `reads_pattern` collects
/// execution: it is then set when an executed command reads the pattern space.
fn program_write_paths(
    program: &[char],
    regex_brackets: bool,
    bsd: bool,
    mut reads_pattern: Option<&mut bool>,
) -> (Vec<String>, bool) {
    let mut paths: Vec<String> = Vec::new();
    let mut index = 0;
    while index < program.len() {
        if py_isspace(program[index]) || ";{}".contains(program[index]) {
            index += 1;
            continue;
        }
        let Some(end) = address_end(program, index, regex_brackets) else {
            return (paths, !bsd);
        };
        index = end;
        skip(program, &mut index, " \t");
        if program.get(index) == Some(&',') {
            index += 1;
            skip(program, &mut index, " \t");
            match address_end(program, index, regex_brackets) {
                Some(end) if end != index => index = end,
                _ => return (paths, !bsd),
            }
        }
        skip(program, &mut index, " \t!");
        let Some(&command) = program.get(index) else {
            return (paths, !bsd);
        };
        index += 1;
        let mut command = command;
        if "{}dDgGhHnNpPxz=F".contains(command) {
            continue;
        }
        if command == '#' {
            index = line_end(program, index);
            continue;
        }
        if command == 's' || command == 'y' {
            if index >= program.len() || matches!(program[index], '\\' | '\n') {
                return (paths, !bsd);
            }
            let delimiter = program[index];
            index += 1;
            let mut pattern = String::new();
            for section in 0..2 {
                let brackets = regex_brackets && command == 's' && section == 0;
                let begin = index;
                let Some(end) = delimited_end(program, index, delimiter, brackets) else {
                    return (paths, !bsd);
                };
                if section == 0 {
                    pattern = text(program, begin, end - 1);
                }
                index = end;
            }
            if command == 'y' {
                continue;
            }
            while index < program.len() && !";\n}".contains(program[index]) {
                let flag = program[index];
                if flag == 'w' {
                    break;
                }
                if flag == 'e' {
                    // Without an execution collector an `e` flag stays unproven.
                    let Some(reads) = reads_pattern.as_deref_mut() else {
                        return (paths, !bsd);
                    };
                    *reads |= pattern != "^.*$";
                    index += 1;
                    continue;
                }
                if !py_isdigit(flag) && !"gpIiMm \t".contains(flag) {
                    return (paths, !bsd);
                }
                index += 1;
            }
            if program.get(index) != Some(&'w') {
                continue;
            }
            index += 1;
            command = 'w';
        }
        match command {
            'w' | 'W' => {
                let end = line_end(program, index);
                let path = text(program, index, end);
                let path = path.trim_start_matches([' ', '\t']);
                if path.is_empty() {
                    return (paths, !bsd);
                }
                if path.contains(['\\', '\0']) {
                    return (paths, true);
                }
                paths.push(path.to_owned());
                index = end;
            }
            'r' | 'R' => index = line_end(program, index),
            'a' | 'i' | 'c' => {
                // BSD text begins after backslash-newline; escaped newlines extend it.
                if program.get(index) == Some(&'\\') && program.get(index + 1) == Some(&'\n') {
                    index += 2;
                }
                let mut end = line_end(program, index);
                while end < program.len() {
                    let mut slash = end;
                    while slash > index && program[slash - 1] == '\\' {
                        slash -= 1;
                    }
                    if (end - slash).is_multiple_of(2) {
                        break;
                    }
                    index = end + 1;
                    end = line_end(program, index);
                }
                index = end;
            }
            ':' | 'b' | 't' | 'T' => {
                let start = index;
                while index < program.len() && !";\n".contains(program[index]) {
                    index += 1;
                }
                let label = text(program, start, index);
                if label
                    .split(py_isspace)
                    .filter(|word| !word.is_empty())
                    .count()
                    > 1
                {
                    // GNU ends labels at whitespace; BSD may consume the whole line.
                    return (paths, true);
                }
            }
            'q' | 'Q' | 'l' | 'L' | 'v' => {
                while program
                    .get(index)
                    .is_some_and(|&ch| py_isdigit(ch) || " .\t".contains(ch))
                {
                    index += 1;
                }
            }
            'e' => {
                let Some(reads) = reads_pattern.as_deref_mut() else {
                    return (paths, !bsd);
                };
                let end = line_end(program, index);
                let operand = text(program, index, end);
                let operand = operand.trim_matches(py_isspace);
                // An empty operand executes the pattern space; keep a semicolon suffix
                // conservatively as pattern execution too.
                *reads |= operand.is_empty() || operand.starts_with(';');
                index = end;
            }
            // Unsupported command letters fail during compilation. Keep any earlier w
            // targets (BSD may open them while compiling), but execution cannot reach
            // later commands. A literal file word such as f.py is not a script.
            _ => return (paths, false),
        }
    }
    (unique(paths), false)
}

/// Union GNU and BSD regex readings; either unproven reading fails closed.
pub(crate) fn sed_write_paths(program: &str, bsd: bool) -> (Vec<String>, bool) {
    let program: Vec<char> = program.chars().collect();
    let (plain, plain_unknown) = program_write_paths(&program, false, bsd, None);
    let (bracket, bracket_unknown) = program_write_paths(&program, true, bsd, None);
    (
        unique(plain.into_iter().chain(bracket)),
        plain_unknown || bracket_unknown,
    )
}

/// Whether an executed command of `program` reads the pattern space, under either regex
/// reading (`sed_execution(program).reads_pattern`).
pub(crate) fn sed_execution_reads_pattern(program: &str) -> bool {
    let program: Vec<char> = program.chars().collect();
    let mut reads = false;
    for brackets in [false, true] {
        program_write_paths(&program, brackets, false, Some(&mut reads));
    }
    reads
}
