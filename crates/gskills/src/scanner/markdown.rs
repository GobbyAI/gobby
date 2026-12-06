use std::borrow::Cow;
use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

use super::{Context, LocatedFinding, Rule, ScanError, scan_text};
use crate::parser::trim as python_trim;

#[derive(Clone, Copy)]
enum Container {
    Quote,
    Item(usize),
}

enum Block {
    Inline {
        range: Range<usize>,
        heading: bool,
    },
    Raw {
        text: String,
        context: Context,
        line: usize,
    },
}

pub(super) fn scan<'a>(
    rules: &[Rule],
    path: &'a str,
    source: &str,
    findings: &mut Vec<LocatedFinding<'a>>,
) -> Result<(), ScanError> {
    // CommonMark's NUL replacement is part of input normalization.
    let source = if source.contains('\0') {
        Cow::Owned(source.replace('\0', "\u{fffd}"))
    } else {
        Cow::Borrowed(source)
    };
    let line_starts: Vec<_> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(offset, _)| offset + 1))
        .collect();
    let line_at = |offset| line_starts.partition_point(|&start| start <= offset);
    let mut containers = Vec::new();
    let mut block = None;
    for (event, range) in Parser::new(&source).into_offset_iter() {
        match event {
            Event::Start(
                Tag::Paragraph | Tag::Heading { .. } | Tag::CodeBlock(_) | Tag::HtmlBlock,
            ) => {
                scan_block(
                    rules,
                    path,
                    &source,
                    &containers,
                    &line_at,
                    block.take(),
                    findings,
                )?;
                block = Some(match event {
                    Event::Start(Tag::Paragraph) => Block::Inline {
                        range,
                        heading: false,
                    },
                    Event::Start(Tag::Heading { .. }) => Block::Inline {
                        range: range.end..range.start,
                        heading: true,
                    },
                    Event::Start(Tag::CodeBlock(kind)) => Block::Raw {
                        text: String::new(),
                        context: Context::Code,
                        line: line_at(range.start)
                            + usize::from(matches!(kind, CodeBlockKind::Fenced(_))),
                    },
                    _ => Block::Raw {
                        text: String::new(),
                        context: Context::Prose,
                        line: line_at(range.start),
                    },
                });
            }
            Event::Start(Tag::BlockQuote(_) | Tag::Item | Tag::List(_))
            | Event::End(TagEnd::BlockQuote(_) | TagEnd::Item | TagEnd::List(_))
            | Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::CodeBlock | TagEnd::HtmlBlock,
            )
            | Event::Rule => {
                scan_block(
                    rules,
                    path,
                    &source,
                    &containers,
                    &line_at,
                    block.take(),
                    findings,
                )?;
                match event {
                    Event::Start(Tag::BlockQuote(_)) => containers.push(Container::Quote),
                    Event::Start(Tag::Item) => {
                        containers.push(Container::Item(item_indent(&source[range])));
                    }
                    Event::End(TagEnd::BlockQuote(_) | TagEnd::Item) => {
                        containers.pop();
                    }
                    _ => {}
                }
            }
            _ => match &mut block {
                Some(Block::Raw { text, .. }) => {
                    // Code/HTML offsets exclude the fence and container
                    // prefixes. A zero-width Text is residual tab indentation.
                    if range.is_empty() {
                        if let Event::Text(indent) = event {
                            text.push_str(&indent);
                        }
                    } else {
                        text.push_str(&source[range]);
                    }
                }
                Some(Block::Inline {
                    range: span,
                    heading,
                }) => {
                    if *heading {
                        span.start = span.start.min(range.start);
                        span.end = span.end.max(range.end);
                    }
                }
                // pulldown-cmark omits paragraph tags in tight lists.
                None => {
                    block = Some(Block::Inline {
                        range,
                        heading: true,
                    })
                }
            },
        }
    }
    scan_block(rules, path, &source, &containers, &line_at, block, findings)
}

fn scan_block<'a>(
    rules: &[Rule],
    path: &'a str,
    source: &str,
    containers: &[Container],
    line_at: &impl Fn(usize) -> usize,
    block: Option<Block>,
    findings: &mut Vec<LocatedFinding<'a>>,
) -> Result<(), ScanError> {
    let (text, context, line) = match block {
        Some(Block::Raw {
            text,
            context,
            line,
        }) => (Cow::Owned(text), context, line),
        Some(Block::Inline { range, .. }) if range.start < range.end => {
            let line = line_at(range.start);
            let raw = &source[range];
            let text = if containers.is_empty() || !raw.contains('\n') {
                Cow::Borrowed(python_trim(raw))
            } else {
                let mut lines = raw.split_inclusive('\n');
                let mut joined = String::from(lines.next().unwrap_or_default());
                for line in lines {
                    append_continuation(&mut joined, line, containers);
                }
                Cow::Owned(python_trim(&joined).to_owned())
            };
            (text, Context::Prose, line)
        }
        _ => return Ok(()),
    };
    if text.is_empty() {
        return Ok(());
    }
    let applicable = rules
        .iter()
        .filter(|rule| rule.spec.scan_context == Context::Any || rule.spec.scan_context == context);
    scan_text(applicable, path, &text, line, findings)
}

fn item_indent(source: &str) -> usize {
    let marker = source.bytes().take_while(u8::is_ascii_digit).count() + 1;
    let spaces = source
        .as_bytes()
        .get(marker..)
        .unwrap_or_default()
        .iter()
        .take_while(|byte| **byte == b' ')
        .count();
    marker + if (1..=4).contains(&spaces) { spaces } else { 1 }
}

fn append_continuation(output: &mut String, mut line: &str, containers: &[Container]) {
    let mut column = 0;
    let mut leftover = 0;
    for container in containers {
        match *container {
            Container::Quote => {
                let prefix = line.bytes().take_while(|byte| *byte == b' ').count();
                if prefix > 3 || !line[prefix..].starts_with('>') {
                    continue;
                }
                line = &line[prefix + 1..];
                column += prefix + 1;
                if let Some(space @ (b' ' | b'\t')) = line.as_bytes().first() {
                    let width = if *space == b'\t' { 4 - column % 4 } else { 1 };
                    line = &line[1..];
                    column += width;
                    leftover = width - 1;
                }
            }
            Container::Item(indent) => {
                let mut remaining = indent.saturating_sub(leftover);
                leftover = leftover.saturating_sub(indent);
                while remaining > 0 {
                    let width = match line.as_bytes().first() {
                        Some(b' ') => 1,
                        Some(b'\t') => 4 - column % 4,
                        _ => break,
                    };
                    let consumed = remaining.min(width);
                    remaining -= consumed;
                    leftover = width - consumed;
                    column += width;
                    line = &line[1..];
                }
            }
        }
    }
    output.extend(std::iter::repeat_n(' ', leftover));
    output.push_str(line);
}
