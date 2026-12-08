//! Bounded environment-effect checks over the shell scanner
//! (`src/gobby/workflows/engine/command_environment.py`).
//!
//! Keyword assignment mode belongs to a shell program, not to flattened match subjects.
//! Opaque executable bodies mentioning the protected variable stay conservative, and a
//! command this check cannot read is a possible setter.

use super::SHELL_DIALECTS;
use super::heredoc::heredoc_free_text;
use super::shell_input_scripts;
use super::subjects::{
    LanguageBodies, executable_command_subjects, pipeline_stages, resolve_substitutions,
    split_segments,
};
use crate::normalize::cwd::SHELL_WRAPPER_DEPTH;
use crate::normalize::launch::Reading;
use crate::normalize::pyre::py_strip;
use crate::normalize::shell::{
    ShellDialect, ShellParseError, ShellScan, ShellToken, scan_shell_command,
};
use crate::normalize::syntax::ShellText;

pub(in crate::normalize) mod parameters;
pub(in crate::normalize) mod stage;

/// The shell options a program may run under: keyword assignment mode, and whether
/// `SHELLOPTS` is exported to child shells. A set holds any of the four combinations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Modes(u8);

impl Modes {
    const PLAIN: Self = Self(1);

    fn bit(keyword: bool, exported: bool) -> u8 {
        1 << (u8::from(keyword) | (u8::from(exported) << 1))
    }

    fn of(keyword: bool, exported: bool) -> Self {
        Self(Self::bit(keyword, exported))
    }

    fn each(self) -> impl Iterator<Item = (bool, bool)> {
        (0..4u8)
            .filter(move |bit| self.0 & (1 << bit) != 0)
            .map(|bit| (bit & 1 != 0, bit & 2 != 0))
    }

    fn map(self, change: impl Fn(bool, bool) -> (bool, bool)) -> Self {
        Self(self.each().fold(0, |set, (keyword, exported)| {
            let (keyword, exported) = change(keyword, exported);
            set | Self::bit(keyword, exported)
        }))
    }

    fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    fn any_keyword(self) -> bool {
        self.each().any(|(keyword, _)| keyword)
    }
}

/// Whether `command` may set the environment variable `variable`, while literal command
/// data and inspection stay allowed.
pub fn command_sets_environment(command: &str, variable: &str) -> bool {
    if py_strip(command).is_empty() {
        return false;
    }
    let check = Check { variable };
    SHELL_DIALECTS.into_iter().any(|dialect| {
        let frame = Frame {
            dialect,
            depth: 0,
            syntax: Syntax::Program,
            literal_reference: false,
        };
        check.program(command, Modes::PLAIN, frame).0
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Syntax {
    Program,
    Argv,
}

/// What one `_program` call threads through its nested calls.
#[derive(Clone, Copy)]
struct Frame {
    dialect: ShellDialect,
    depth: usize,
    syntax: Syntax,
    literal_reference: bool,
}

impl Frame {
    /// A nested program read with the same options and reference state.
    fn nested(self, syntax: Syntax) -> Self {
        Self {
            depth: self.depth + 1,
            syntax,
            ..self
        }
    }
}

struct Check<'a> {
    variable: &'a str,
}

impl Check<'_> {
    /// `re.search(rf"(?<![A-Za-z0-9_]){variable}(?![A-Za-z0-9_])", text)`.
    fn token(&self, text: &str) -> bool {
        let identifier =
            |ch: Option<char>| ch.is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        text.match_indices(self.variable).any(|(start, found)| {
            !identifier(text[..start].chars().next_back())
                && !identifier(text[start + found.len()..].chars().next())
        })
    }

    /// `_program`: whether `source` may set the variable, and the modes it leaves.
    fn program(&self, source: &str, modes: Modes, frame: Frame) -> (bool, Modes) {
        if frame.depth >= SHELL_WRAPPER_DEPTH {
            return (frame.literal_reference || self.token(source), modes);
        }
        let mut frame = frame;
        frame.literal_reference |= self.token(source);
        let Ok(original) = scan_shell_command(source, frame.dialect) else {
            return (frame.literal_reference, modes);
        };
        frame.literal_reference |= original.tokens.iter().any(|word| self.token(&word.value));
        let mut substitutions = Vec::new();
        let text = ShellText::new(source);
        if frame.syntax == Syntax::Program
            && original.spans.iter().any(|&(start, end)| {
                self.parameter_sets(
                    text.slice(start, text.len()),
                    parameters::Quoting::Word,
                    Some(end - start),
                    frame.literal_reference,
                    Some(&mut substitutions),
                )
            })
        {
            return (true, modes);
        }
        if original.heredocs.iter().any(|heredoc| {
            !heredoc.quoted
                && self.parameter_sets(
                    &heredoc.text,
                    parameters::Quoting::Heredoc,
                    None,
                    frame.literal_reference,
                    Some(&mut substitutions),
                )
        }) {
            return (true, modes);
        }
        for body in &substitutions {
            if self.program(body, modes, frame.nested(Syntax::Program)).0 {
                return (true, modes);
            }
        }
        // Bodies were checked with their original quotes above. Project them out of the
        // owner without importing their shell options or treating data as code.
        let Ok(mut projected) = resolve_substitutions(
            source,
            frame.depth,
            &mut Vec::new(),
            LanguageBodies::Subjects,
        ) else {
            // Python raises here; an unreadable program is a possible setter.
            return (true, modes);
        };
        let mut source = projected.swap_remove(0);
        let scan = match self.owner_scan(&mut source, &mut frame) {
            Ok(Some(scan)) => scan,
            Ok(None) => return (true, modes),
            Err(_) => return (self.token(&source), modes),
        };
        self.segments(&source, &scan, modes, frame)
    }

    /// Scan the projected owner. A heredoc body the shell may expand or run is checked,
    /// then removed from the owner. `Ok(None)` is a possible setter found on the way.
    fn owner_scan(
        &self,
        source: &mut String,
        frame: &mut Frame,
    ) -> Result<Option<ShellScan>, ShellParseError> {
        let scan = scan_shell_command(source, frame.dialect)?;
        frame.literal_reference |= scan.tokens.iter().any(|word| self.token(&word.value));
        if scan.heredocs.is_empty() {
            return Ok(Some(scan));
        }
        if scan.heredocs.iter().any(|heredoc| {
            !heredoc.quoted
                && self.parameter_sets(
                    &heredoc.text,
                    parameters::Quoting::Heredoc,
                    None,
                    frame.literal_reference,
                    None,
                )
        }) {
            return Ok(None);
        }
        let chars: Vec<char> = source.chars().collect();
        let owner = heredoc_free_text(&chars, 0, chars.len(), &scan.heredocs);
        let owner_subjects = executable_command_subjects(&owner, LanguageBodies::Subjects);
        if executable_command_subjects(source, LanguageBodies::Subjects)
            .iter()
            .any(|subject| !owner_subjects.contains(subject) && self.token(subject))
        {
            return Ok(None);
        }
        *source = owner;
        scan_shell_command(source, frame.dialect).map(Some)
    }

    /// The segment walk of `_program`, over the projected owner's scan.
    fn segments(
        &self,
        source: &str,
        scan: &ShellScan,
        mut modes: Modes,
        frame: Frame,
    ) -> (bool, Modes) {
        let text = ShellText::new(source);
        if frame.syntax == Syntax::Program
            && scan.spans.iter().any(|&(start, end)| {
                self.parameter_sets(
                    text.slice(start, end),
                    parameters::Quoting::Word,
                    None,
                    false,
                    None,
                )
            })
        {
            return (true, modes);
        }
        let mut previous_end = 0;
        for (first, last) in split_segments(&scan.tokens) {
            let initial = modes;
            let conditional = scan.tokens[previous_end..first]
                .iter()
                .any(|word| !word.quoted && matches!(word.value.as_str(), "&&" | "||"));
            previous_end = last + 1;
            let tokens = &scan.tokens[first..=last];
            let spans = &scan.spans[first..=last];
            let segment_text = text.slice(spans[0].0, spans[spans.len() - 1].1);
            match shell_input_scripts(segment_text, Reading::Python) {
                Ok(scripts) if !scripts.iter().any(|script| self.token(script)) => {}
                _ => return (true, modes),
            }
            let stages = pipeline_stages(tokens);
            let stage_count = stages.len();
            for (index, stage) in stages.iter().enumerate() {
                let stage_tokens: Vec<&ShellToken> = stage.iter().map(|&at| &tokens[at]).collect();
                let raw_words: Vec<&str> = stage
                    .iter()
                    .map(|&at| text.slice(spans[at].0, spans[at].1))
                    .collect();
                let stage = stage::Stage {
                    tokens: &stage_tokens,
                    raw_words: &raw_words,
                    text: segment_text,
                };
                match self.stage(&stage, modes, frame) {
                    stage::Outcome::Sets => return (true, modes),
                    stage::Outcome::Skipped => {}
                    stage::Outcome::Modes(stage_modes) => {
                        if stage_count == 1
                            || (frame.dialect == ShellDialect::Zsh && index == stage_count - 1)
                        {
                            modes = stage_modes;
                        }
                    }
                }
            }
            if conditional {
                modes = modes.union(initial);
            }
            if scan
                .tokens
                .get(previous_end)
                .is_some_and(|token| token.value == "&")
            {
                modes = initial;
            }
        }
        (false, modes)
    }
}
