use super::{HeredocBody, ShellToken};
use crate::normalize::syntax::ShellText;

pub(in crate::normalize) struct PendingHeredoc {
    pub(in crate::normalize) delimiter: String,
    pub(in crate::normalize) strip_tabs: bool,
    pub(in crate::normalize) quoted: bool,
    pub(in crate::normalize) opener: usize,
}

fn line<'a>(text: &ShellText<'a>, start: usize, strip_tabs: bool) -> (&'a str, usize) {
    let newline = text.find(start, text.len(), '\n');
    let end = newline.unwrap_or(text.len());
    let content = text.slice(start, end);
    let content = if strip_tabs {
        content.trim_start_matches('\t')
    } else {
        content
    };
    (content, end + usize::from(newline.is_some()))
}

pub(in crate::normalize) fn take_bodies(
    text: &ShellText<'_>,
    mut index: usize,
    pending: Vec<PendingHeredoc>,
    output: &mut Vec<HeredocBody>,
) -> usize {
    for heredoc in pending {
        let start = index;
        let mut lines = Vec::new();
        let mut terminated = false;
        while index < text.len() {
            let (content, next) = line(text, index, heredoc.strip_tabs);
            index = next;
            if content == heredoc.delimiter {
                terminated = true;
                break;
            }
            lines.push(content);
        }
        output.push(HeredocBody {
            text: lines.join("\n"),
            quoted: heredoc.quoted,
            terminated,
            opener: heredoc.opener,
            start,
            end: index,
        });
        if !terminated {
            break;
        }
    }
    index
}

pub(in crate::normalize) fn skip_heredocs(
    text: &ShellText<'_>,
    tokens: &[ShellToken],
    mut index: usize,
) -> usize {
    for pair in tokens.windows(2) {
        let operator = pair[0]
            .value
            .trim_start_matches(|ch: char| ch.is_ascii_digit());
        if pair[0].quoted || !matches!(operator, "<<" | "<<-") {
            continue;
        }
        while index < text.len() {
            let (content, next) = line(text, index, operator == "<<-");
            index = next;
            if content == pair[1].value {
                break;
            }
        }
    }
    index
}
