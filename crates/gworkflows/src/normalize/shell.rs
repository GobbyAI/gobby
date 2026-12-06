#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ShellDialect {
    #[default]
    Bash,
    Zsh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellToken {
    pub value: String,
    pub quoted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeredocBody {
    pub text: String,
    pub quoted: bool,
    pub terminated: bool,
    pub opener: usize,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShellScan {
    pub tokens: Vec<ShellToken>,
    pub spans: Vec<(usize, usize)>,
    pub heredocs: Vec<HeredocBody>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ShellParseError {
    UnclosedQuoteOrEscape,
    UnclosedSubstitution,
    NestingLimit,
}

/// Scan a command with source offsets measured in Unicode code points.
pub fn scan_shell_command(
    _command: &str,
    _dialect: ShellDialect,
) -> Result<ShellScan, ShellParseError> {
    Ok(ShellScan::default())
}

pub fn tokenize_shell_command(
    command: &str,
    heredoc_bodies: Option<&mut Vec<String>>,
) -> Result<Vec<ShellToken>, ShellParseError> {
    let scan = scan_shell_command(command, ShellDialect::Bash)?;
    if let Some(bodies) = heredoc_bodies {
        bodies.extend(
            scan.heredocs
                .into_iter()
                .filter(|body| body.terminated)
                .map(|body| body.text),
        );
    }
    Ok(scan.tokens)
}

/// Return terminated heredoc bodies, or an empty list when the command cannot be tokenized.
pub fn extract_heredoc_bodies(command: &str) -> Vec<String> {
    let mut bodies = Vec::new();
    if tokenize_shell_command(command, Some(&mut bodies)).is_err() {
        bodies.clear();
    }
    bodies
}

#[cfg(test)]
pub(super) mod patterns {
    #[derive(Debug, PartialEq, Eq)]
    pub(in crate::normalize) struct PatternError;

    pub(in crate::normalize) fn command_substitution(
        _text: &str,
    ) -> Result<Option<usize>, PatternError> {
        Ok(None)
    }

    pub(in crate::normalize) fn fd_duplication(
        _text: &str,
        _start: usize,
    ) -> Result<Option<usize>, PatternError> {
        Ok(None)
    }

    pub(in crate::normalize) fn fd_output_word(_text: &str) -> bool {
        false
    }

    pub(in crate::normalize) fn fd_duplication_word(_text: &str) -> bool {
        false
    }
}
