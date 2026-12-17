use serde_json::{Map, Value};
use uuid::Uuid;

use crate::store::{MemoryStore, StoreError};

#[derive(Debug, thiserror::Error)]
pub(crate) enum PromptError {
    #[error("Unsupported prompt template syntax")]
    Syntax { path: String },
    #[error("Prompt template not found: {0}")]
    Missing(String),
    #[error("Undefined prompt variable: {0}")]
    Undefined(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub(crate) struct Prompt {
    parts: Vec<Part>,
    defaults: Map<String, Value>,
}

enum Part {
    Text(String),
    Variable {
        name: String,
        fallback: Option<String>,
    },
}

impl Prompt {
    pub(crate) async fn load(
        store: &MemoryStore,
        path: &str,
        project: Option<Uuid>,
    ) -> Result<Self, PromptError> {
        Self::load_from_pool(store.pool(), path, project).await
    }

    pub(crate) async fn load_from_pool(
        pool: &gobby_core::postgres_pool::Pool,
        path: &str,
        project: Option<Uuid>,
    ) -> Result<Self, PromptError> {
        let connection = pool.get().await.map_err(StoreError::from)?;
        let row = connection
            .query_opt(
                "SELECT content, variables FROM prompts WHERE name = $1 AND enabled AND
                   ((scope = 'project' AND project_id = $2) OR
                    (scope IN ('global', 'bundled') AND project_id IS NULL))
                 ORDER BY CASE scope WHEN 'project' THEN 1 WHEN 'global' THEN 2 ELSE 3 END
                 LIMIT 1",
                &[&path, &project],
            )
            .await
            .map_err(StoreError::from)?
            .ok_or_else(|| PromptError::Missing(path.to_owned()))?;
        let body: String = row.try_get(0).map_err(StoreError::from)?;
        let variables: Option<Value> = row.try_get(1).map_err(StoreError::from)?;
        let defaults = variables
            .as_ref()
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, spec)| {
                (
                    name.clone(),
                    spec.get("default").cloned().unwrap_or(Value::Null),
                )
            })
            .collect();
        let parts = parse(&body).ok_or_else(|| PromptError::Syntax {
            path: path.to_owned(),
        })?;
        Ok(Self { parts, defaults })
    }

    pub(crate) fn render(&self, context: &Map<String, Value>) -> Result<String, PromptError> {
        let mut rendered = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) => rendered.push_str(text),
                Part::Variable { name, fallback } => {
                    if let Some(value) = context.get(name).or_else(|| self.defaults.get(name)) {
                        match value {
                            Value::String(text) => rendered.push_str(text),
                            value => rendered.push_str(&python_repr(value)),
                        }
                    } else if let Some(text) = fallback {
                        rendered.push_str(text);
                    } else {
                        return Err(PromptError::Undefined(name.clone()));
                    }
                }
            }
        }
        Ok(rendered)
    }
}

fn parse(body: &str) -> Option<Vec<Part>> {
    let body = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut remaining = body.strip_suffix('\n').unwrap_or(&body);
    let mut parts = Vec::new();
    while let Some(index) = remaining.find('{') {
        let (text, tail) = remaining.split_at(index);
        if !text.is_empty() {
            parts.push(Part::Text(text.to_owned()));
        }
        if let Some(expression) = tail.strip_prefix("{{") {
            let (expression, rest) = expression.split_once("}}")?;
            let (name, filter) = expression.split_once('|').unwrap_or((expression, ""));
            let name = name.trim();
            let mut characters = name.chars();
            if !characters
                .next()
                .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
                || !characters.all(|ch| ch == '_' || ch.is_alphanumeric())
                || matches!(name, "true" | "false" | "none" | "True" | "False" | "None")
            {
                return None;
            }
            let fallback = if expression.contains('|') {
                let argument = filter.trim().strip_prefix("default")?.trim_start();
                let literal = argument.strip_prefix('(')?.strip_suffix(')')?.trim();
                Some(string_literal(literal)?)
            } else {
                None
            };
            parts.push(Part::Variable {
                name: name.to_owned(),
                fallback,
            });
            remaining = rest;
        } else if tail.starts_with("{%") || tail.starts_with("{#") {
            return None;
        } else {
            parts.push(Part::Text("{".to_owned()));
            remaining = &tail[1..];
        }
    }
    parts.push(Part::Text(remaining.to_owned()));
    Some(parts)
}

fn string_literal(source: &str) -> Option<String> {
    let quote = source.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let mut input = source.strip_prefix(quote)?.strip_suffix(quote)?.chars();
    let mut literal = String::new();
    while let Some(ch) = input.next() {
        match ch {
            '\\' => match input.next()? {
                'n' => literal.push('\n'),
                'r' => literal.push('\r'),
                't' => literal.push('\t'),
                '\\' => literal.push('\\'),
                '\'' => literal.push('\''),
                '"' => literal.push('"'),
                _ => return None,
            },
            ch if ch == quote => return None,
            ch => literal.push(ch),
        }
    }
    Some(literal)
}

pub(crate) fn python_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(value) => match value.as_f64().filter(|_| value.is_f64()) {
            Some(float) => python_float(float),
            None => value.to_string(),
        },
        Value::String(value) => python_quote(value),
        Value::Array(items) => {
            let items = items.iter().map(python_repr).collect::<Vec<_>>().join(", ");
            format!("[{items}]")
        }
        Value::Object(items) => {
            let items = items
                .iter()
                .map(|(key, value)| format!("{}: {}", python_quote(key), python_repr(value)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{items}}}")
        }
    }
}

/// Python's float `repr`: Rust's shortest form, with Python's signed two-digit exponent.
fn python_float(value: f64) -> String {
    let text = format!("{value:?}");
    let Some((mantissa, exponent)) = text.split_once('e') else {
        return text;
    };
    let (sign, digits) = match exponent.strip_prefix('-') {
        Some(digits) => ('-', digits),
        None => ('+', exponent),
    };
    format!("{mantissa}e{sign}{digits:0>2}")
}

fn python_quote(value: &str) -> String {
    use std::fmt::Write as _;

    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut quoted = String::from(quote);
    for ch in value.chars() {
        match ch {
            ch if ch == quote || ch == '\\' => {
                quoted.push('\\');
                quoted.push(ch);
            }
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            ch if !python_printable(ch) => {
                let code = u32::from(ch);
                let _ = match code {
                    0..=0xff => write!(quoted, "\\x{code:02x}"),
                    0x100..=0xffff => write!(quoted, "\\u{code:04x}"),
                    _ => write!(quoted, "\\U{code:08x}"),
                };
            }
            ch => quoted.push(ch),
        }
    }
    quoted.push(quote);
    quoted
}

/// Python's `str.isprintable()` for one character.
fn python_printable(ch: char) -> bool {
    if ch.is_ascii() {
        return !ch.is_control();
    }
    // Invisible marks and fillers, such as the emoji variation selector, that
    // `escape_debug` escapes and Python prints.
    if matches!(
        ch,
        '\u{34f}' | '\u{115f}'..='\u{1160}' | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180d}'
            | '\u{180f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{ffa0}'
            | '\u{e0100}'..='\u{e01ef}'
    ) {
        return true;
    }
    // `str::escape_debug` escapes unprintable characters anywhere, and combining
    // marks, which Python prints, only in first place.
    let probe = format!("a{ch}");
    !ch.is_whitespace() && probe.escape_debug().eq(probe.chars())
}
