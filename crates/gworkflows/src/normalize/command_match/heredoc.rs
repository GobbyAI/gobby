//! Heredoc text removal and execution classification for one shell segment, as
//! `src/gobby/workflows/engine/command_matching_heredoc.py` does.

use std::sync::LazyLock;

use regex::Regex;

use crate::normalize::commands::shell_command_name;
use crate::normalize::env::strip_shell_wrappers;
use crate::normalize::execution::{SHELLS, shell_execution};
use crate::normalize::launch::shell_stdin;
use crate::normalize::shell::{HeredocBody, ShellToken};
use crate::normalize::words::{UnwrapOptions, unwrap};

/// Every other stdin consumer conservatively retains executable heredoc text.
const DATA_CONSUMERS: [&str; 4] = ["cat", "tee", "git", "gh"];
pub(crate) static OUTPUT_PROCESS_SUBSTITUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r">(?:\\\n)*\(").expect("output substitution pattern"));

/// Remove only the bodies that start within `cursor..end`, both in code points.
pub(super) fn heredoc_free_text(
    command: &[char],
    mut cursor: usize,
    end: usize,
    heredocs: &[HeredocBody],
) -> String {
    let mut text = String::new();
    for heredoc in heredocs {
        if cursor <= heredoc.start && heredoc.start < end {
            text.extend(&command[cursor..heredoc.start.max(cursor)]);
            cursor = heredoc.end.min(end);
        }
    }
    text.extend(&command[cursor.min(end)..end]);
    text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeredocSource {
    Shell,
    Language,
}

pub(super) struct HeredocExecution {
    stage_of: Vec<usize>,
    consumer_executes: Vec<bool>,
    downstream_shell: Vec<bool>,
    raw_outproc: bool,
    pub(super) source: HeredocSource,
    language_stage: Vec<bool>,
}

impl HeredocExecution {
    pub(super) fn may_execute(&self, heredoc: &HeredocBody, opener: usize) -> bool {
        if !heredoc.terminated || self.raw_outproc {
            return true;
        }
        let owner = self.stage_of[opener];
        self.consumer_executes[owner] || self.downstream_shell[owner]
    }

    /// The classification as `classify_heredoc_execution` returns it, for the probes.
    #[cfg(feature = "test-support")]
    pub(super) fn probe_json(&self) -> serde_json::Value {
        serde_json::json!({
            "stage_of": self.stage_of,
            "consumer_executes": self.consumer_executes,
            "downstream_shell": self.downstream_shell,
            "raw_outproc": self.raw_outproc,
            "source": match self.source {
                HeredocSource::Shell => "shell",
                HeredocSource::Language => "language",
            },
            "language_stage": self.language_stage,
        })
    }

    /// Whether known language source has no potential shell consumer.
    pub(super) fn runs_language(&self, heredoc: &HeredocBody, opener: usize) -> bool {
        let owner = self.stage_of[opener];
        heredoc.terminated
            && self.language_stage[owner]
            && !self.downstream_shell[owner]
            && !self.raw_outproc
    }
}

/// Classify every stage once, for constant-time checks of its heredocs.
pub(super) fn classify_heredoc_execution(
    tokens: &[ShellToken],
    raw: &str,
    stages: &[Vec<String>],
    language_stage: Vec<bool>,
) -> HeredocExecution {
    let mut stage_of = Vec::with_capacity(tokens.len());
    let mut stage = 0;
    for token in tokens {
        stage_of.push(stage);
        if !token.quoted && token.value == "|" {
            stage += 1;
        }
    }
    // A bare exec preserves stdin. Option-bearing and opaque wrappers stay conservative.
    let consumers: Vec<Vec<String>> = stages
        .iter()
        .map(|words| {
            let words = strip_shell_wrappers(words);
            if words.first().is_some_and(|word| word == "exec") {
                strip_shell_wrappers(&words[1..])
            } else {
                words
            }
        })
        .collect();
    let unwrapped: Vec<Vec<String>> = stages
        .iter()
        .map(|words| unwrap(words, UnwrapOptions::default()).words)
        .collect();
    let parse_only: Vec<bool> = unwrapped
        .iter()
        .map(|words| shell_execution(words, true, false).is_some_and(|run| run.parse_only))
        .collect();
    let consumer_executes = consumers
        .iter()
        .enumerate()
        .map(|(index, words)| {
            words.first().is_some_and(|word| {
                !DATA_CONSUMERS.contains(&shell_command_name(word)) && !parse_only[index]
            })
        })
        .collect();
    let mut downstream_shell = vec![false; stages.len()];
    let mut shell_seen = false;
    for index in (0..stages.len()).rev() {
        downstream_shell[index] = shell_seen;
        shell_seen |= unwrapped[index]
            .first()
            .is_some_and(|word| SHELLS.contains(&shell_command_name(word)) && !parse_only[index]);
    }
    let shell_source = unwrapped.iter().enumerate().any(|(index, words)| {
        words.first().is_some_and(|word| {
            !parse_only[index] && (shell_stdin(words) || shell_command_name(word) == "ssh")
        })
    });
    HeredocExecution {
        stage_of,
        consumer_executes,
        downstream_shell,
        raw_outproc: OUTPUT_PROCESS_SUBSTITUTION.is_match(raw),
        source: if shell_source {
            HeredocSource::Shell
        } else {
            HeredocSource::Language
        },
        language_stage,
    }
}
