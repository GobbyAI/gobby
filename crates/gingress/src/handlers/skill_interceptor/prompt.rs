//! Prompt-surface `/gobby` and `$gobby` commands: routing, bounded help and unknown names
//! (Python `_intercept_skill_command`, `_generate_help_content`, `_skill_not_found_context`).
//! The menu functions here also render the Skill tool's menu.

use std::collections::HashSet;

use gobby_runtime::pystr::{isspace, lower, strip};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    Catalog, InstalledSkill, SkillInterceptionError, SkillMetadataSource, capability_context,
    installed, lookup, operator_directive, skill_directive, split,
};

/// The opening line of every help answer.
pub const HELP_DIRECTIVE: &str =
    "Display this help immediately and finish. Make zero tool calls.\n\n";

/// Renders a stored prompt template with the given variables, or `None` when no usable
/// template exists, which selects the built-in text.
pub type PromptTemplate<'a> = dyn Fn(&Map<String, Value>) -> Option<String> + 'a;

/// A recognised prompt command.
#[derive(Debug, PartialEq, Eq)]
pub struct PromptCommand {
    /// `$gobby` when the prompt starts with `$`, otherwise `/gobby`.
    pub prefix: &'static str,
    request: String,
    operator_commands: bool,
}

/// What a prompt command resolves to.
#[derive(Debug, PartialEq, Eq)]
pub enum PromptRoute {
    Help,
    Unknown(String),
    Context(String),
}

/// The command in an already trimmed prompt, if it is one. Python's pattern is
/// `^[/$]gobby(?::(\S+))?(?:\s+(.*)|\s*)$`, case-insensitive.
pub fn prompt_command(prompt: &str) -> Option<PromptCommand> {
    let prefix = match prompt.chars().next()? {
        '/' => "/gobby",
        '$' => "$gobby",
        _ => return None,
    };
    let rest = &prompt[1..];
    if !rest.get(..5)?.eq_ignore_ascii_case("gobby") {
        return None;
    }
    let rest = &rest[5..];
    let (name, rest) = match rest.strip_prefix(':') {
        Some(after) => {
            let end = after.find(isspace).unwrap_or(after.len());
            if end == 0 {
                return None;
            }
            (Some(&after[..end]), &after[end..])
        }
        None => (None, rest),
    };
    if rest
        .chars()
        .next()
        .is_some_and(|character| !isspace(character))
    {
        return None;
    }
    let args = strip(rest);
    let request = match name {
        Some(name) if args.is_empty() => name.to_owned(),
        Some(name) => format!("{name} {args}"),
        None => args.to_owned(),
    };
    Some(PromptCommand {
        prefix,
        request,
        operator_commands: name.is_none(),
    })
}

/// Route a command. Only a skill-name lookup reads `source`.
pub async fn route_prompt(
    command: &PromptCommand,
    catalog_json: Option<&str>,
    source: Option<&dyn SkillMetadataSource>,
    project: Option<Uuid>,
) -> Result<PromptRoute, SkillInterceptionError> {
    let request = command.request.as_str();
    if request.is_empty()
        || request.eq_ignore_ascii_case("help")
        || request.eq_ignore_ascii_case("skill")
    {
        return Ok(PromptRoute::Help);
    }
    let (mut name, mut args) = split(request);
    if name.eq_ignore_ascii_case("help") {
        return Ok(PromptRoute::Help);
    }
    let catalog = Catalog::parse(catalog_json)?;
    let explicit_skill = name.eq_ignore_ascii_case("skill");
    if explicit_skill {
        (name, args) = split(args);
    } else {
        if command.operator_commands
            && let Some(context) = operator_directive(name, args)
        {
            return Ok(PromptRoute::Context(context));
        }
        let capability_name = name.to_lowercase();
        if let Some(capability) = catalog
            .capabilities
            .iter()
            .find(|item| item.name == capability_name)
        {
            // Python returns the route's context alone, without the arguments.
            let (context, _) = capability_context(capability, args, command.prefix);
            return Ok(PromptRoute::Context(context));
        }
    }
    let installed = installed(source, project, false).await?;
    Ok(match lookup(&installed, name) {
        Some(skill) => PromptRoute::Context(skill_directive(skill, args)),
        None => PromptRoute::Unknown(name.to_owned()),
    })
}

/// The capability and standalone-skill lists at one description limit.
pub fn help_lists(
    catalog_json: Option<&str>,
    skills: &[InstalledSkill],
    prefix: &str,
    limit: usize,
) -> Result<(String, String), SkillInterceptionError> {
    Ok(lists(&Catalog::parse(catalog_json)?, skills, prefix, limit))
}

/// The first help text within `ceiling` bytes at description limits 120, 60 and 0, or the
/// over-limit text. A byte count is never below the character count, so it alone decides.
pub fn help_content(
    catalog_json: Option<&str>,
    skills: &[InstalledSkill],
    prefix: &str,
    ceiling: usize,
    template: &PromptTemplate<'_>,
) -> Result<String, SkillInterceptionError> {
    let catalog = Catalog::parse(catalog_json)?;
    for limit in [120, 60, 0] {
        let (capabilities, standalone) = lists(&catalog, skills, prefix, limit);
        let fallback = format!(
            "{HELP_DIRECTIVE}# Gobby\n\nCapabilities:\n\n{capabilities}\n\nInstalled skills:\n\n\
             {standalone}\n\nUse `{prefix} <capability> references` for topics."
        );
        let values = Map::from_iter([
            ("skills_list".to_owned(), Value::from(standalone)),
            ("capabilities_list".to_owned(), Value::from(capabilities)),
            ("command_prefix".to_owned(), Value::from(prefix)),
        ]);
        let content = template(&values).unwrap_or(fallback);
        if content.len() <= ceiling {
            return Ok(content);
        }
    }
    Ok(format!(
        "{HELP_DIRECTIVE}Gobby help exceeds the display limit. Use `{prefix} skills` to browse skills."
    ))
}

/// Help when a read failed.
pub fn help_unavailable() -> String {
    format!("{HELP_DIRECTIVE}Gobby help is unavailable.")
}

/// Up to five suggested names for an unknown one. Unlike the menu, the router's own name
/// may be suggested, as in Python.
pub fn close_matches(skills: &[InstalledSkill], name: &str) -> Vec<String> {
    let name = lower(name);
    let mut close: Vec<String> = skills
        .iter()
        .filter(|skill| !skill.hidden() && lower(&skill.name).contains(&name))
        .map(|skill| skill.name.clone())
        .collect();
    close.sort_unstable();
    close.truncate(5);
    close
}

/// The not-found text, without the help that follows it.
pub fn not_found_content(
    name: &str,
    close: &[String],
    prefix: &str,
    template: &PromptTemplate<'_>,
) -> String {
    let values = Map::from_iter([
        ("skill_name".to_owned(), Value::from(name)),
        ("close_matches".to_owned(), Value::from(close.to_vec())),
        ("command_prefix".to_owned(), Value::from(prefix)),
    ]);
    template(&values).unwrap_or_else(|| {
        let mut lines = vec![format!("Skill '{name}' not found.")];
        if !close.is_empty() {
            lines.push(String::new());
            lines.push("Did you mean:".to_owned());
            lines.extend(close.iter().map(|item| format!("  - `{prefix} {item}`")));
        }
        lines.push(String::new());
        lines.push(format!(
            "Run `{prefix}` or `{prefix} help` to see all available skills."
        ));
        lines.join("\n")
    })
}

fn lists(
    catalog: &Catalog,
    skills: &[InstalledSkill],
    prefix: &str,
    limit: usize,
) -> (String, String) {
    let standalone = standalone_menu(catalog, skills, prefix, limit);
    (
        capability_menu(catalog, prefix, limit),
        if standalone.is_empty() {
            "No installed standalone skills.".to_owned()
        } else {
            standalone
        },
    )
}

/// Python `capability_menu`.
pub(super) fn capability_menu(catalog: &Catalog, prefix: &str, limit: usize) -> String {
    catalog
        .capabilities
        .iter()
        .map(|item| menu_entry(prefix, &item.name, &item.description, limit))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Python `standalone_menu`: visible skills sorted by name.
pub(super) fn standalone_menu(
    catalog: &Catalog,
    skills: &[InstalledSkill],
    prefix: &str,
    limit: usize,
) -> String {
    let names: HashSet<&str> = catalog
        .capabilities
        .iter()
        .map(|item| item.name.as_str())
        .collect();
    let mut visible: Vec<_> = skills
        .iter()
        .filter(|skill| skill.visible_in_menu())
        .collect();
    visible.sort_by(|left, right| left.name.cmp(&right.name));
    visible
        .into_iter()
        .map(|skill| {
            // Language skills lead with their standards, then a long topic inventory.
            let description = if skill.description.contains("coding standards") {
                skill.description.split(':').next().unwrap_or_default()
            } else {
                &skill.description
            };
            if names.contains(skill.name.as_str()) {
                menu_entry(prefix, &format!("skill {}", skill.name), description, limit)
            } else {
                menu_entry(prefix, &skill.name, description, limit)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Python `_menu_entry`.
fn menu_entry(prefix: &str, name: &str, description: &str, limit: usize) -> String {
    let mut entry = format!("- `{prefix} {name}`");
    let summary = menu_description(&with_prefix(description, prefix), limit);
    if !summary.is_empty() {
        entry.push_str(" — ");
        entry.push_str(&summary);
    }
    entry
}

/// Python `re.sub(r"(?<![\w/])[/$]gobby\b", prefix, text)`.
fn with_prefix(text: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous: Option<char> = None;
    let mut rest = text;
    while let Some(character) = rest.chars().next() {
        let command = (rest.starts_with("/gobby") || rest.starts_with("$gobby"))
            && previous.is_none_or(|before| !word_character(before) && before != '/')
            && rest[6..]
                .chars()
                .next()
                .is_none_or(|after| !word_character(after));
        if command {
            out.push_str(prefix);
            previous = Some('y');
            rest = &rest[6..];
        } else {
            out.push(character);
            previous = Some(character);
            rest = &rest[character.len_utf8()..];
        }
    }
    out
}

/// Python `_menu_description`: the first sentence, shortened like `textwrap.shorten`.
fn menu_description(description: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    // Sentence boundaries require whitespace: .NET, .moat and ASP.NET are words.
    let description = strip(description);
    let mut characters = description.char_indices().peekable();
    let mut sentence = description;
    while let Some((index, character)) = characters.next() {
        if matches!(character, '.' | '!' | '?')
            && characters.peek().is_some_and(|(_, next)| isspace(*next))
        {
            sentence = &description[..index + 1];
            break;
        }
    }
    shorten(sentence, limit)
}

const PLACEHOLDER: &str = "…";

/// Python `textwrap.shorten(text, width, placeholder="…")`: collapse whitespace, then keep
/// the chunks of one wrapped line that leave room for the placeholder.
fn shorten(text: &str, width: usize) -> String {
    let collapsed = text
        .split(isspace)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.chars().count() <= width {
        return collapsed;
    }
    // TextWrapper._wrap_chunks with max_lines=1, on reversed chunks.
    let mut chunks: Vec<String> = wrap_chunks(&collapsed)
        .into_iter()
        .rev()
        .map(str::to_owned)
        .collect();
    let mut line: Vec<String> = Vec::new();
    let mut length = 0;
    while let Some(chunk) = chunks.last() {
        let size = chunk.chars().count();
        if length + size > width {
            break;
        }
        length += size;
        line.extend(chunks.pop());
    }
    if let Some(chunk) = chunks.last_mut()
        && chunk.chars().count() > width
    {
        long_word(chunk, &mut line, width - length);
        length = line.iter().map(|chunk| chunk.chars().count()).sum();
    }
    if line.last().is_some_and(|chunk| chunk.trim().is_empty()) {
        length -= line.pop().map_or(0, |chunk| chunk.chars().count());
    }
    let ends = chunks.is_empty() || (chunks.len() == 1 && chunks[0].trim().is_empty());
    if ends && length <= width {
        return line.concat();
    }
    let placeholder = PLACEHOLDER.chars().count();
    while let Some(chunk) = line.last() {
        if !chunk.trim().is_empty() && length + placeholder <= width {
            return line.concat() + PLACEHOLDER;
        }
        length -= chunk.chars().count();
        line.pop();
    }
    PLACEHOLDER.to_owned()
}

/// TextWrapper._handle_long_word with break_long_words and break_on_hyphens. With no
/// space left it adds an empty piece, as Python does.
fn long_word(chunk: &mut String, line: &mut Vec<String>, space_left: usize) {
    let characters: Vec<char> = chunk.chars().collect();
    let mut end = space_left;
    if let Some(hyphen) = characters[..space_left]
        .iter()
        .rposition(|character| *character == '-')
        && hyphen > 0
        && characters[..hyphen]
            .iter()
            .any(|character| *character != '-')
    {
        end = hyphen + 1;
    }
    line.push(characters[..end].iter().collect());
    *chunk = characters[end..].iter().collect();
}

/// TextWrapper.wordsep_re over whitespace-collapsed text: spaces, em-dashes between words,
/// and words split after a hyphen that joins letters.
fn wrap_chunks(text: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    for (index, word) in text.split(' ').enumerate() {
        if index != 0 {
            chunks.push(" ");
        }
        word_chunks(word, &mut chunks);
    }
    chunks
}

fn word_chunks<'a>(word: &'a str, chunks: &mut Vec<&'a str>) {
    let characters: Vec<(usize, char)> = word.char_indices().collect();
    let at = |index: usize| characters.get(index).map(|(_, character)| *character);
    let offset = |index: usize| characters.get(index).map_or(word.len(), |(byte, _)| *byte);
    // Python's `[^\d\W]`.
    let letter = |index: usize| at(index).is_some_and(|c| c == '_' || c.is_alphabetic());
    let word_punct =
        |index: usize| at(index).is_some_and(|c| word_character(c) || "!\"'&.,?".contains(c));
    // `-{2,}` followed by a word character.
    let dashes = |index: usize| {
        let run = characters[index..]
            .iter()
            .take_while(|(_, character)| *character == '-')
            .count();
        (run >= 2 && at(index + run).is_some_and(word_character)).then_some(run)
    };
    let mut start = 0;
    while start < characters.len() {
        if start > 0
            && word_punct(start - 1)
            && let Some(run) = dashes(start)
        {
            chunks.push(&word[offset(start)..offset(start + run)]);
            start += run;
            continue;
        }
        let mut end = start + 1;
        loop {
            if end >= characters.len() {
                chunks.push(&word[offset(start)..]);
                start = characters.len();
                break;
            }
            let joins = (end >= 2 && letter(end - 1) && letter(end - 2))
                || (end >= 3 && letter(end - 1) && at(end - 2) == Some('-') && letter(end - 3));
            let hyphen = at(end) == Some('-')
                && joins
                && letter(end + 1)
                && (letter(end + 2) || (at(end + 2) == Some('-') && letter(end + 3)));
            if hyphen {
                chunks.push(&word[offset(start)..offset(end + 1)]);
                start = end + 1;
                break;
            }
            if word_punct(end - 1) && dashes(end).is_some() {
                chunks.push(&word[offset(start)..offset(end)]);
                start = end;
                break;
            }
            end += 1;
        }
    }
}

/// Python's `\w`.
fn word_character(character: char) -> bool {
    character == '_' || character.is_alphanumeric()
}

#[cfg(test)]
mod tests;
