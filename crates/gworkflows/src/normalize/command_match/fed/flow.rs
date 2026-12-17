//! Literal text that reaches a shell through a data flow instead of the shell's own stdin.
//!
//! Four flows are followed: a command substitution that copies stdin, a variable filled by
//! `read`, a coprocess's input descriptor, and `xargs` operands. A producer's literal text
//! is carried into the stage that receives it, and each script built from that text is
//! reported as it would run. This reading only adds scripts. A flow past its bounds, or into
//! a command list it cannot read, is an error, which every caller reads as a match.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use regex::Captures;

use crate::normalize::commands::shell_command_name;
use crate::normalize::compound::command_substitution_bodies;
use crate::normalize::launch::{
    GROUP_MARKER, PROCESS_INPUT_MARKER, PROCESS_OUTPUT_MARKER, Reading, basename, executable_words,
    indexed, native_piped_to_shell, piped_stages, process_output_to_shell, segment_consumes,
    separator, shell_script, unwrapped_words,
};
use crate::normalize::shell::{
    HeredocBody, ShellDialect, ShellParseError, ShellToken, is_shell_output_redirection_token,
    scan_shell_command,
};
use crate::normalize::syntax::providers::{is_identifier, prepare};
use crate::normalize::words::{UnwrapOptions, assignment, option_word_count, unwrap};

use super::super::variables::REFERENCE;
use super::{here_strings, producer_scripts};

/// The name that stands for a command substitution copying stdin.
const STDIN: &str = "__gobby_stdin";
const STDIN_REFERENCE: &str = "${__gobby_stdin}";
/// The nesting this reading follows.
const MAX_DEPTH: usize = 24;
/// The bytes this reading may read or build while it follows one command's flows.
const MAX_WORK: usize = 1 << 22;
/// The scripts one command's flows may build.
const MAX_SCRIPTS: usize = 4096;
const READ_VALUES: &[&str] = &["-a", "-A", "-d", "-i", "-n", "-N", "-p", "-t", "-u"];

type Followed<T = ()> = Result<T, ShellParseError>;

/// The scripts a shell runs from literal text that one of the four flows carries to it. A
/// command this cannot read adds nothing; a flow it cannot follow to its end is an error.
pub(super) fn flow_scripts(command: &str) -> Followed<Vec<String>> {
    let mut flow = Flow::default();
    flow.command(command, 0)?;
    Ok(flow.scripts)
}

/// A prepared command list.
struct Stream {
    /// The length of its source: what judging one of its consumers may cost.
    size: usize,
    tokens: Vec<ShellToken>,
    /// In the order of their openers.
    heredocs: Vec<HeredocBody>,
    expansions: Vec<String>,
}

impl Stream {
    fn read(source: &str, depth: usize) -> Followed<Self> {
        let (prepared, expansions) = prepare(&mark_stdin_copies(source)?, depth, false)?;
        let mut scan = scan_shell_command(&prepared, ShellDialect::Bash)?;
        scan.heredocs.sort_by_key(|heredoc| heredoc.opener);
        Ok(Self {
            size: source.len(),
            tokens: scan.tokens,
            heredocs: scan.heredocs,
            expansions,
        })
    }

    fn segments(&self) -> Vec<(usize, usize)> {
        let mut segments = Vec::new();
        let mut start = 0;
        for end in 0..=self.tokens.len() {
            if end == self.tokens.len() || separator(&self.tokens[end]) {
                segments.push((start, end));
                start = end + 1;
            }
        }
        segments
    }

    /// The heredocs that open in one segment.
    fn heredocs(&self, (start, end): (usize, usize)) -> &[HeredocBody] {
        let before = |limit| {
            self.heredocs
                .partition_point(|heredoc| heredoc.opener < limit)
        };
        &self.heredocs[before(start)..before(end)]
    }

    /// The bodies of the output process substitutions one segment writes to.
    fn output_bodies(&self, (start, end): (usize, usize), words: &[String]) -> Vec<&str> {
        let tee = words.first().is_some_and(|first| basename(first) == "tee");
        self.tokens[start..end]
            .windows(2)
            .filter(|pair| tee || is_shell_output_redirection_token(&pair[0]))
            .filter_map(|pair| indexed(&PROCESS_OUTPUT_MARKER, &pair[1].value, &self.expansions))
            .collect()
    }

    /// One segment's tokens with the target of its last redirect. The scanner ends the
    /// segment at the `&` of `1>&`, so that target lies past the end.
    fn redirected(&self, (start, end): (usize, usize)) -> &[ShellToken] {
        &self.tokens[start..self.tokens.len().min(end + 2)]
    }

    /// Whether `tokens`, from [`Self::redirected`], send output to the input of the
    /// coprocess `name`.
    fn writes_to(tokens: &[ShellToken], name: &str) -> bool {
        let target = format!("${{{name}[1]}}");
        tokens.iter().enumerate().any(|(index, token)| {
            let redirects = |back: usize| {
                index
                    .checked_sub(back)
                    .is_some_and(|before| is_shell_output_redirection_token(&tokens[before]))
            };
            token.value.contains(&target)
                && (redirects(1) || (redirects(2) && tokens[index - 1].value == "&"))
        })
    }
}

/// What a stage reads: one line of the fed text, and the names that hold fed text.
struct Fed<'a> {
    line: &'a str,
    names: HashMap<String, Cow<'a, str>>,
    /// This is the text's first line. `xargs` takes the whole text, so it is read once.
    leading: bool,
    /// A `read` took the line, so the text's other lines can differ.
    filled: bool,
}

impl<'a> Fed<'a> {
    fn new(input: &'a str, line: &'a str, leading: bool) -> Self {
        Self {
            line,
            names: HashMap::from([(STDIN.to_owned(), Cow::Borrowed(input))]),
            leading,
            filled: false,
        }
    }

    /// The fed text a reference names.
    fn value(&self, reference: &Captures<'_>) -> Option<&str> {
        let name = reference
            .name("bare")
            .or_else(|| reference.name("braced"))?;
        self.names.get(name.as_str()).map(Cow::as_ref)
    }

    /// Fill the names a `read` command sets from the current line.
    fn fill(&mut self, args: &[String]) {
        self.filled = true;
        let mut index = 0;
        while let Some(option) = args.get(index).filter(|arg| arg.starts_with('-')) {
            let count = option_word_count(option, READ_VALUES, true, &[]);
            if count == 2
                && option.ends_with(['a', 'A'])
                && let Some(name) = args.get(index + 1)
            {
                self.names.insert(name.clone(), Cow::Borrowed(self.line));
            }
            index += count;
        }
        let names = args.get(index..).unwrap_or_default();
        let Some((last, firsts)) = names.split_last() else {
            self.names
                .insert("REPLY".to_owned(), Cow::Borrowed(self.line));
            return;
        };
        let mut rest = self.line.trim();
        for name in firsts {
            let (word, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            self.names.insert(name.clone(), Cow::Borrowed(word));
            rest = tail.trim_start();
        }
        self.names.insert(last.clone(), Cow::Borrowed(rest));
    }
}

#[derive(Default)]
struct Flow {
    scripts: Vec<String>,
    emitted: HashSet<String>,
    seen: HashSet<String>,
    work: usize,
}

impl Flow {
    /// Spend `cost` bytes of the work bound.
    fn charge(&mut self, cost: usize) -> Followed {
        self.work = self.work.saturating_add(cost).saturating_add(1);
        if self.work > MAX_WORK {
            return Err(ShellParseError::NestingLimit);
        }
        Ok(())
    }

    fn push(&mut self, script: String) -> Followed {
        if self.emitted.insert(script.clone()) {
            self.scripts.push(script);
        }
        if self.scripts.len() > MAX_SCRIPTS {
            return Err(ShellParseError::NestingLimit);
        }
        Ok(())
    }

    /// `text` with the fed names replaced, or `None` when it names none of them.
    fn expand(&mut self, fed: &Fed<'_>, text: &str) -> Followed<Option<String>> {
        let values = REFERENCE
            .captures_iter(text)
            .filter_map(|reference| fed.value(&reference).map(str::len));
        let (count, grown) = values.fold((0usize, 0usize), |(count, grown), length| {
            (count + 1, grown.saturating_add(length))
        });
        if count == 0 {
            return Ok(None);
        }
        // Charged before it is built, because a name can double at each assignment.
        self.charge(grown.saturating_add(text.len()))?;
        let expanded = REFERENCE.replace_all(text, |reference: &Captures<'_>| {
            fed.value(reference).unwrap_or(&reference[0]).to_owned()
        });
        Ok(Some(expanded.into_owned()))
    }

    /// `words` with the fed names replaced, or `None` when they name none of them.
    fn expand_words(&mut self, fed: &Fed<'_>, words: &[String]) -> Followed<Option<Vec<String>>> {
        let mut named = false;
        let mut expanded = Vec::with_capacity(words.len());
        for word in words {
            let built = self.expand(fed, word)?;
            named |= built.is_some();
            expanded.push(built.unwrap_or_else(|| word.clone()));
        }
        Ok(named.then_some(expanded))
    }

    /// What a producer prints, charged before it is built: `printf` reuses its format for
    /// each argument.
    fn printed(&mut self, words: &[String]) -> Followed<Vec<String>> {
        let length: usize = words.iter().map(|word| word.len() + 1).sum();
        let format = words.get(1).map_or(0, String::len);
        self.charge(format.saturating_mul(words.len()).saturating_add(length))?;
        Ok(producer_scripts(words))
    }

    /// The stages the pipe at `end` feeds. Each walk is charged, because every stage of one
    /// pipeline can start its own.
    fn piped(&mut self, stream: &Stream, end: usize) -> Followed<Vec<(usize, usize)>> {
        let stages: Vec<_> = piped_stages(&stream.tokens, end).collect();
        self.charge(stages.last().map_or(0, |last| last.1 - end))?;
        Ok(stages)
    }

    /// The literal text redirected into one segment's stdin.
    fn inputs(
        &mut self,
        stream: &Stream,
        (start, end): (usize, usize),
        depth: usize,
    ) -> Followed<Vec<String>> {
        let segment = &stream.tokens[start..end];
        let mut inputs: Vec<String> = here_strings(segment).collect();
        let heredocs = stream.heredocs((start, end)).iter();
        inputs.extend(heredocs.map(|heredoc| heredoc.text.clone()));
        for pair in segment.windows(2) {
            if !pair[0].quoted
                && matches!(pair[0].value.as_str(), "<" | "0<")
                && let Some(body) =
                    indexed(&PROCESS_INPUT_MARKER, &pair[1].value, &stream.expansions)
            {
                self.charge(body.len())?;
                let producer = Stream::read(body, depth + 1)?;
                let words = unwrapped_words(&producer.tokens);
                if literal_producer(&words) && !producer.tokens.iter().any(separator) {
                    inputs.extend(self.printed(&words)?);
                }
            }
        }
        Ok(inputs)
    }

    /// Carry each literal producer's text to the stages that receive it.
    fn command(&mut self, source: &str, depth: usize) -> Followed {
        // A nested list is part of its parent's source, so the parent's charge covers this scan.
        if depth > MAX_DEPTH || !may_flow(source) {
            return Ok(());
        }
        self.charge(source.len())?;
        if !self.seen.insert(source.to_owned()) {
            return Ok(());
        }
        let Ok(stream) = Stream::read(source, depth) else {
            return Ok(());
        };
        let segments = stream.segments();
        let mut coprocesses = Vec::new();
        for (position, &(start, end)) in segments.iter().enumerate() {
            let segment = &stream.tokens[start..end];
            if let Some(name) = coprocess_name(&executable_words(segment)) {
                coprocesses.push((name, (start, end)));
            }
            let words = unwrapped_words(segment);
            if literal_producer(&words) {
                let mut stages = self.piped(&stream, end)?;
                let mut runs = false;
                let redirected = stream.redirected((start, end));
                let length = size(redirected);
                for (name, stage) in &coprocesses {
                    self.charge(length.saturating_add(name.len()))?;
                    if !Stream::writes_to(redirected, name) {
                        continue;
                    }
                    stages.push(*stage);
                    self.charge(stream.size)?;
                    let consumer = &stream.tokens[stage.0..stage.1];
                    runs |= segment_consumes(consumer, &stream.expansions, 0, Reading::Native)?;
                }
                let bodies = stream.output_bodies((start, end), &words);
                if !(stages.is_empty() && bodies.is_empty()) {
                    for text in self.printed(&words)? {
                        self.feed(&stream, &text, &stages, &bodies, depth)?;
                        if runs {
                            self.push(text)?;
                        }
                    }
                }
            }
            let reads = words.first().is_some_and(|first| first == "read");
            for text in self.inputs(&stream, (start, end), depth)? {
                self.follow(&text, |flow, fed| {
                    flow.stage(&stream, (start, end), depth, fed)?;
                    if reads {
                        // The names outlive the redirect; the stdin it supplied does not.
                        fed.names.remove(STDIN);
                        for &later in &segments[position + 1..] {
                            flow.stage(&stream, later, depth, fed)?;
                        }
                    }
                    Ok(())
                })?;
            }
        }
        for body in &stream.expansions {
            self.command(body, depth + 1)?;
        }
        Ok(())
    }

    /// Follow `text` into each stage and output substitution that receives it.
    fn feed(
        &mut self,
        stream: &Stream,
        text: &str,
        stages: &[(usize, usize)],
        bodies: &[&str],
        depth: usize,
    ) -> Followed {
        for &stage in stages {
            self.follow(text, |flow, fed| flow.stage(stream, stage, depth, fed))?;
        }
        for body in bodies {
            self.follow(text, |flow, fed| flow.stream(body, depth + 1, fed))?;
        }
        Ok(())
    }

    /// Run `step` for each distinct line of `text`, as a `read` loop sees them, or once when
    /// nothing on the way reads a line.
    fn follow(
        &mut self,
        text: &str,
        mut step: impl FnMut(&mut Self, &mut Fed<'_>) -> Followed,
    ) -> Followed {
        self.charge(text.len())?;
        let mut seen = HashSet::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let leading = seen.is_empty();
            if !seen.insert(line) {
                continue;
            }
            let mut fed = Fed::new(text, line, leading);
            step(self, &mut fed)?;
            if !fed.filled {
                break;
            }
        }
        Ok(())
    }

    /// Follow the fed text through a nested command list.
    fn stream(&mut self, source: &str, depth: usize, fed: &mut Fed<'_>) -> Followed {
        if depth > MAX_DEPTH {
            return Err(ShellParseError::NestingLimit);
        }
        self.charge(source.len())?;
        let stream = Stream::read(source, depth)?;
        for segment in stream.segments() {
            self.stage(&stream, segment, depth, fed)?;
        }
        Ok(())
    }

    /// Follow the fed text through one command.
    fn stage(
        &mut self,
        stream: &Stream,
        (start, end): (usize, usize),
        depth: usize,
        fed: &mut Fed<'_>,
    ) -> Followed {
        if depth > MAX_DEPTH {
            return Err(ShellParseError::NestingLimit);
        }
        let segment = &stream.tokens[start..end];
        self.charge(size(segment))?;
        let raw = executable_words(segment);
        for (name, value) in raw.iter().filter_map(|word| assignment(word)) {
            if let Some(value) = self.expand(fed, value)? {
                fed.names.insert(name.to_owned(), Cow::Owned(value));
            }
        }
        let launcher = unwrap(
            &raw,
            UnwrapOptions {
                stop_at_xargs: true,
                ..UnwrapOptions::default()
            },
        )
        .words;
        let xargs = launcher
            .split_first()
            .filter(|(first, _)| shell_command_name(first) == "xargs");
        if fed.leading
            && let Some((_, args)) = xargs
            && let Some(input) = fed.names.get(STDIN)
        {
            self.xargs(args, input)?;
        }
        let words = unwrapped_words(segment);
        let Some(first) = words.first() else {
            return Ok(());
        };
        if first == "read" {
            self.charge(fed.line.len())?;
            fed.fill(&words[1..]);
            return Ok(());
        }
        let expanded = self.expand_words(fed, &words)?;
        if let Some(expanded) = &expanded
            && expanded[0] != *first
        {
            self.push(expanded.join(" "))?;
        }
        if let Some(script) = shell_script(&words, Reading::Native) {
            if let Some(script) = self.expand(fed, &script)? {
                self.push(script)?;
            }
            // `xargs` takes the fed text, so the command it runs does not read it.
            if xargs.is_none() {
                self.stream(&script, depth + 1, fed)?;
            }
        }
        let expansions = &stream.expansions;
        let bodies = stream.output_bodies((start, end), &words);
        if let Some(printed) = expanded.filter(|_| literal_producer(&words)) {
            let stages = self.piped(stream, end)?;
            if !(stages.is_empty() && bodies.is_empty()) {
                self.charge(stream.size)?;
                let runs = native_piped_to_shell(&stream.tokens, end, expansions)?
                    || process_output_to_shell(segment, &words, expansions, 0, Reading::Native)?;
                for text in self.printed(&printed)? {
                    self.feed(stream, &text, &stages, &bodies, depth + 1)?;
                    if runs {
                        self.push(text)?;
                    }
                }
            }
        }
        for text in here_strings(segment) {
            if let Some(text) = self.expand(fed, &text)? {
                self.charge(stream.size)?;
                if segment_consumes(segment, expansions, 0, Reading::Native)? {
                    self.push(text)?;
                }
            }
        }
        for word in &words {
            if let Some(body) = indexed(&GROUP_MARKER, word, expansions) {
                self.stream(body, depth + 1, fed)?;
            }
        }
        for body in bodies {
            self.stream(body, depth + 1, fed)?;
        }
        Ok(())
    }

    /// Report the `-c` scripts `xargs` builds from `input`. A script the operands leave
    /// unchanged is not built from them.
    fn xargs(&mut self, words: &[String], input: &str) -> Followed {
        let mut options = XargsOptions::default();
        let command = options.read(words);
        let fixed = argv_script(command);
        let length: usize = command.iter().map(|word| word.len() + 1).sum();
        let copies = options.replace.as_ref().map_or(1, |replace| {
            command
                .iter()
                .map(|word| word.matches(replace.as_str()).count())
                .sum()
        });
        // Dividing the input reads each byte once and copies it at most twice.
        self.charge(input.len().saturating_mul(3))?;
        for operands in options.operands(input) {
            let given: usize = operands.iter().map(|operand| operand.len() + 1).sum();
            // One join of the operands, each copy of it, and the command's own words.
            self.charge(
                given
                    .saturating_mul(copies.saturating_add(1))
                    .saturating_add(length),
            )?;
            let argv: Vec<String> = match &options.replace {
                Some(replace) => {
                    let operand = operands.join(" ");
                    command
                        .iter()
                        .map(|word| word.replace(replace.as_str(), &operand))
                        .collect()
                }
                None => command.iter().cloned().chain(operands).collect(),
            };
            if let Some(script) = argv_script(&argv).filter(|built| fixed.as_ref() != Some(built)) {
                self.push(script)?;
            }
        }
        Ok(())
    }
}

/// Whether `source`, or a list nested in it, can hand text from one command to another: by a
/// pipe, an output redirect or `>(`, or an input redirect. A `<(` alone hands over a path.
fn may_flow(source: &str) -> bool {
    source.contains(['|', '>'])
        || source
            .split('<')
            .skip(1)
            .any(|after| !after.starts_with('('))
}

/// Whether the words print their own text. An expansion in it stays as its marker.
fn literal_producer(words: &[String]) -> bool {
    words
        .first()
        .is_some_and(|first| matches!(shell_command_name(first), "echo" | "printf"))
}

/// The bytes a segment's tokens hold.
fn size(tokens: &[ShellToken]) -> usize {
    tokens.iter().map(|token| token.value.len() + 1).sum()
}

/// The name of the coprocess a command starts. Only a compound command can be named.
fn coprocess_name(words: &[String]) -> Option<String> {
    if words.first()? != "coproc" {
        return None;
    }
    Some(match (words.get(1), words.get(2)) {
        (Some(name), Some(body)) if is_identifier(name) && GROUP_MARKER.is_match(body) => {
            name.clone()
        }
        _ => "COPROC".to_owned(),
    })
}

/// `source` with each command substitution that copies stdin written as a [`STDIN`]
/// reference, so it expands as the other fed names do.
fn mark_stdin_copies(source: &str) -> Followed<String> {
    let spans = scan_shell_command(source, ShellDialect::Bash)?.spans;
    let (masked, bodies) = command_substitution_bodies(source, &spans, 0)?;
    let masked: Vec<char> = masked.chars().collect();
    let chars: Vec<char> = source.chars().collect();
    let mut marked = String::new();
    let mut copied = 0;
    for (opening, body) in bodies {
        if opening < copied || !copies_stdin(&body) {
            continue;
        }
        // The mask fills a body with underscores and keeps both of its delimiters.
        let find = |from: usize, wanted: fn(char) -> bool| {
            (from..masked.len()).find(|&index| wanted(masked[index]))
        };
        let Some(close) = find(opening, |ch| matches!(ch, '(' | '`'))
            .and_then(|open| find(open + 1, |ch| ch != '_'))
        else {
            continue;
        };
        marked.extend(&chars[copied..opening]);
        marked.push_str(STDIN_REFERENCE);
        copied = close + 1;
    }
    marked.extend(&chars[copied..]);
    Ok(marked)
}

/// Whether a substitution's body prints its stdin unchanged.
fn copies_stdin(body: &str) -> bool {
    let stdin = |word: &str| matches!(word, "-" | "/dev/stdin" | "/dev/fd/0");
    let Ok(scan) = scan_shell_command(body.trim(), ShellDialect::Bash) else {
        return false;
    };
    let tokens = scan.tokens;
    if tokens.iter().any(separator) {
        return false;
    }
    let mut redirected = false;
    for (index, token) in tokens.iter().enumerate() {
        if !token.quoted && token.value.trim_start_matches('0').starts_with('<') {
            if !tokens.get(index + 1).is_some_and(|next| stdin(&next.value)) {
                return false;
            }
            redirected = true;
        }
    }
    match unwrapped_words(&tokens).split_first() {
        Some((first, args)) => {
            shell_command_name(first) == "cat"
                && args.iter().all(|arg| stdin(arg) || arg.starts_with('-'))
        }
        None => redirected,
    }
}

/// How `xargs` divides its input and where the parts go.
#[derive(Default)]
struct XargsOptions {
    whole: bool,
    delimiter: Option<String>,
    replace: Option<String>,
    each_line: bool,
    batch: Option<usize>,
}

impl XargsOptions {
    fn set(&mut self, option: &str, value: Option<&str>) {
        let value = || value.unwrap_or_default().to_owned();
        match option {
            "0" | "null" => self.whole = true,
            "d" | "delimiter" => self.delimiter = Some(value()),
            "I" | "J" | "i" | "replace" => {
                self.replace = Some(value())
                    .filter(|text| !text.is_empty())
                    .or_else(|| Some("{}".to_owned()));
            }
            "L" | "l" | "max-lines" => self.each_line = true,
            "n" | "max-args" => self.batch = value().parse().ok().filter(|&count| count > 0),
            _ => {}
        }
    }

    /// Read the leading options and return the command words after them.
    fn read<'a>(&mut self, mut words: &'a [String]) -> &'a [String] {
        const VALUES: [char; 11] = ['a', 'I', 'J', 'n', 'P', 'L', 's', 'E', 'd', 'R', 'S'];
        const LONG_VALUES: [&str; 6] = [
            "arg-file",
            "max-args",
            "max-chars",
            "max-procs",
            "process-slot-var",
            "delimiter",
        ];
        while let Some((word, rest)) = words.split_first() {
            let Some(option) = word.strip_prefix('-').filter(|option| !option.is_empty()) else {
                break;
            };
            words = rest;
            if option == "-" {
                break;
            }
            let mut next = || {
                let (value, rest) = words.split_first()?;
                words = rest;
                Some(value.as_str())
            };
            if let Some(long) = option.strip_prefix('-') {
                match long.split_once('=') {
                    Some((name, value)) => self.set(name, Some(value)),
                    None if LONG_VALUES.contains(&long) => {
                        let value = next();
                        self.set(long, value);
                    }
                    None => self.set(long, None),
                }
                continue;
            }
            for (index, letter) in option.char_indices() {
                let attached = Some(&option[index + letter.len_utf8()..])
                    .filter(|attached| !attached.is_empty());
                let name = letter.to_string();
                if VALUES.contains(&letter) {
                    let value = attached.or_else(&mut next);
                    self.set(&name, value);
                    break;
                }
                // `-i` and `-l` take only an attached value.
                self.set(&name, attached);
                if matches!(letter, 'i' | 'l') {
                    break;
                }
            }
        }
        words
    }

    /// The operand lists `input` supplies, one for each command run.
    fn operands(&self, input: &str) -> Vec<Vec<String>> {
        if self.replace.is_some() && !self.whole && self.delimiter.is_none() {
            return input
                .lines()
                .map(|line| vec![line.trim_start().to_owned()])
                .collect();
        }
        let items = if self.whole {
            vec![input.to_owned()]
        } else if let Some(delimiter) = &self.delimiter {
            let delimiter = match delimiter.as_str() {
                "\\n" => "\n",
                "\\t" => "\t",
                "\\0" => "\0",
                other => other,
            };
            input.split(delimiter).map(str::to_owned).collect()
        } else if self.each_line {
            return input.lines().map(xargs_words).collect();
        } else {
            xargs_words(input)
        };
        let batch = if self.replace.is_some() {
            1
        } else {
            self.batch.unwrap_or(items.len()).max(1)
        };
        items.chunks(batch).map(<[String]>::to_vec).collect()
    }
}

/// The script of the shell an argument list runs, if it runs one.
fn argv_script(argv: &[String]) -> Option<String> {
    let argv = unwrap(argv, UnwrapOptions::default()).words;
    shell_script(&argv, Reading::Native)
}

/// `xargs`'s own words: blanks separate them, and quotes and backslashes protect blanks.
fn xargs_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => word.get_or_insert_default().push(ch),
            None if ch.is_whitespace() => words.extend(word.take()),
            None if matches!(ch, '\'' | '"') => {
                quote = Some(ch);
                word.get_or_insert_default();
            }
            None if ch == '\\' => word.get_or_insert_default().extend(chars.next()),
            None => word.get_or_insert_default().push(ch),
        }
    }
    words.extend(word);
    words
}
