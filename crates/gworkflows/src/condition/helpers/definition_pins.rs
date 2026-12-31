//! New bundled-definition dependencies in tests and engine source
//! (`condition_helpers_definition_pins.py`): the pins of one source, and the pins a write adds.
//!
//! Python's `ast.parse` is `parse_module`. A typed syntax error keeps Python's YAML and regex
//! fallback; a depth, resource, opaque or unsupported-syntax refusal answers a fixed refusal and
//! no pins, so the caller keeps the guard.

mod analysis;
pub mod projection;
pub(crate) mod rule;
mod walk;
mod yaml;

pub use yaml::{YamlLoader, load as load_yaml};

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use ruff_python_ast::token::TokenKind;
use ruff_python_parser::{Mode, lexer};

use crate::normalize::pyre::py_word_char;
use crate::normalize::python_source::{ModuleAst, PythonSourceError, parse_module};

/// `functools.lru_cache(maxsize=4)` of the catalog.
pub const CACHE_CAPACITY: usize = 4;

/// `_SELECTION_FIELDS`, sorted as the fallback pattern joins them.
const SELECTION_FIELDS: [&str; 19] = [
    "agent",
    "agent_definition",
    "agent_definition_name",
    "agent_name",
    "agent_type",
    "agents",
    "definition",
    "definition_name",
    "pipeline",
    "pipeline_name",
    "pipelines",
    "rule",
    "rule_name",
    "rules",
    "step_workflow",
    "step_workflow_name",
    "workflow",
    "workflow_name",
    "workflows",
];

/// `_TEMPLATE_TREE`.
const TEMPLATE_TREE: &str = "install/shared/workflows";

static FALLBACK_SELECTION: LazyLock<Regex> = LazyLock::new(|| {
    let fields = SELECTION_FIELDS.join("|");
    Regex::new(&format!(r#"\b({fields})["']?\s*[:=]\s*["']([^"']+)["']"#))
        .expect("fallback selection pattern")
});

/// Why a source's pins could not be read. Each answer keeps the guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinRefusal {
    /// The source or a trace through it passed a nesting limit.
    Depth,
    /// The source or a trace through it passed a size or work limit.
    Resource,
    /// The parser broke its contract.
    Opaque,
    /// The source uses syntax Python 3.14 does not accept.
    Unsupported,
}

impl PinRefusal {
    /// The fixed reason a projection reports. It names no source text.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Depth => "definition source nests too deeply to inspect",
            Self::Resource => "definition source is too large to inspect",
            Self::Opaque => "definition source could not be inspected",
            Self::Unsupported => "definition source uses unsupported syntax",
        }
    }
}

/// The module parser `definition_pins` uses; tests inject refusals through it.
pub type SourceParser<'p> = &'p dyn Fn(&str) -> Result<ModuleAst, PythonSourceError>;

/// `definition_pins(source, names)`.
pub fn definition_pins(source: &str, names: &BTreeSet<String>) -> Result<Vec<String>, PinRefusal> {
    definition_pins_with(source, names, &parse_module, &load_yaml)
}

/// `definition_pins(source, names)` over `parse` and the YAML loader `yaml`.
pub fn definition_pins_with(
    source: &str,
    names: &BTreeSet<String>,
    parse: SourceParser<'_>,
    yaml: YamlLoader<'_>,
) -> Result<Vec<String>, PinRefusal> {
    let mut mentions: Vec<String> = distinctive_names(source, names)
        .into_iter()
        .map(|name| format!("definition:{name}"))
        .collect();
    match parse(source) {
        Ok(module) => analysis::module_pins(&module, names, yaml, mentions),
        Err(PythonSourceError::Syntax { .. }) => {
            // Non-Python fixtures and incomplete source still get explicit-key checks.
            let mut pins = yaml::pins(source, &yaml(source)?, names)?;
            pins.extend(
                FALLBACK_SELECTION
                    .captures_iter(source)
                    .filter_map(|captures| captures.get(2))
                    .filter(|name| names.contains(name.as_str()))
                    .map(|name| format!("definition:{}", name.as_str())),
            );
            mentions.extend(pins);
            Ok(mentions)
        }
        Err(PythonSourceError::UnsupportedSyntax { .. }) => Err(PinRefusal::Unsupported),
        Err(PythonSourceError::OpaqueParserFailure) => Err(PinRefusal::Opaque),
        Err(PythonSourceError::Depth { .. }) => Err(PinRefusal::Depth),
        Err(PythonSourceError::Resource) => Err(PinRefusal::Resource),
    }
}

/// `re.split(r"[/.*?\[\]]", value)`.
fn template_parts(value: &str) -> impl Iterator<Item = &str> {
    value.split(['/', '.', '*', '?', '[', ']'])
}

/// `str.isidentifier()`: one name or keyword token spanning the whole text.
fn is_identifier(text: &str) -> bool {
    let mut lexer = lexer::lex(text, Mode::Module);
    let token = lexer.next_token();
    let range = lexer.current_range();
    (token == TokenKind::Identifier || token.is_keyword())
        && range.start().to_usize() == 0
        && range.end().to_usize() == text.len()
}

/// `_distinctive_name_pattern(names).finditer(source)`: compound names match even in prose.
///
/// Python joins the sorted names into `(?<![\w-])(?:a|b)(?![\w-])`. This scan finds the same
/// matches in one pass, so the length of an ordinary source cannot exhaust a regex step limit.
fn distinctive_names<'s>(source: &'s str, names: &BTreeSet<String>) -> Vec<&'s str> {
    let mut by_first: BTreeMap<char, Vec<&str>> = BTreeMap::new();
    let mut has_empty = false;
    for name in names.iter().filter(|name| !is_identifier(name)) {
        match name.chars().next() {
            Some(first) => by_first.entry(first).or_default().push(name),
            None => has_empty = true,
        }
    }
    let mut found = Vec::new();
    // Python spells an empty join `(?!)`, which also covers a lone empty name.
    if by_first.is_empty() {
        return found;
    }
    let mut at = 0;
    let mut previous = None;
    loop {
        let rest = &source[at..];
        let next = rest.chars().next();
        if is_name_border(previous) {
            // The empty name sorts first. After its match Python still tries the others here.
            if has_empty && is_name_border(next) {
                found.push(&rest[..0]);
            }
            let name = next
                .and_then(|first| by_first.get(&first))
                .into_iter()
                .flatten()
                .find(|name| {
                    rest.strip_prefix(**name)
                        .is_some_and(|after| is_name_border(after.chars().next()))
                });
            if let Some(name) = name {
                found.push(&rest[..name.len()]);
                at += name.len();
                previous = name.chars().next_back();
                continue;
            }
        }
        let Some(ch) = next else {
            return found;
        };
        at += ch.len_utf8();
        previous = Some(ch);
    }
}

/// Whether the neighbour `ch` lets a name begin or end beside it: `[\w-]` does not.
fn is_name_border(ch: Option<char>) -> bool {
    ch.is_none_or(|ch| ch != '-' && !py_word_char(ch))
}

/// One catalog file as `discover_definition_names` keys it: path, mtime in nanoseconds, size.
pub type CatalogEntry = (String, i128, u64);

/// The definition names of the last `CACHE_CAPACITY` catalog snapshots.
#[derive(Default)]
pub struct CatalogCache(Lru<Vec<CatalogEntry>, Arc<BTreeSet<String>>>);

impl CatalogCache {
    /// The names of `snapshot`, read through `load` on a miss.
    pub fn names<E>(
        &mut self,
        snapshot: &[CatalogEntry],
        load: impl FnOnce() -> Result<BTreeSet<String>, E>,
    ) -> Result<Arc<BTreeSet<String>>, E> {
        self.0.get_or_insert_with(snapshot, || load().map(Arc::new))
    }
}

/// A least-recently-used map of `CACHE_CAPACITY` entries, as `functools.lru_cache` keeps them.
/// A failed computation is not cached.
pub struct Lru<K, V>(VecDeque<(K, V)>);

impl<K, V> Default for Lru<K, V> {
    fn default() -> Self {
        Self(VecDeque::with_capacity(CACHE_CAPACITY + 1))
    }
}

impl<K, V: Clone> Lru<K, V> {
    fn get_or_insert_with<Q, E>(
        &mut self,
        key: &Q,
        make: impl FnOnce() -> Result<V, E>,
    ) -> Result<V, E>
    where
        Q: ToOwned<Owned = K> + PartialEq + ?Sized,
        K: std::borrow::Borrow<Q>,
    {
        if let Some(index) = self.0.iter().position(|(cached, _)| cached.borrow() == key) {
            let entry = self.0.remove(index).expect("cached entry");
            let value = entry.1.clone();
            self.0.push_back(entry);
            return Ok(value);
        }
        let value = make()?;
        self.0.push_back((key.to_owned(), value.clone()));
        if self.0.len() > CACHE_CAPACITY {
            self.0.pop_front();
        }
        Ok(value)
    }
}
