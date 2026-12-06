//! pydantic v2 validation order and `model_dump(mode="json")` output over the declared models.
//!
//! A model reports its `mode="before"` refusal alone. Otherwise it validates each declared
//! field in order, then refuses extras in input order when forbidden, then runs its
//! `mode="after"` validators only when nothing above failed; the first failure wins.

use serde_json::{Map, Value};

use super::ValidationIssue;
use super::python;
use super::rules::{self, FieldCheck};
use super::schema::{Absent, Field, Model, PROTOCOL, Ty};

pub(super) struct Engine {
    /// `model_validate(..., extra="forbid")`, which reaches every nested model.
    pub(super) forbid_extras: bool,
}

fn child(location: &[String], part: &str) -> Vec<String> {
    let mut next = location.to_vec();
    next.push(part.to_owned());
    next
}

fn issue(location: &[String], message: impl Into<String>) -> ValidationIssue {
    ValidationIssue {
        location: location.to_vec(),
        message: message.into(),
    }
}

fn value_error(message: &str) -> String {
    format!("Value error, {message}")
}

impl Engine {
    pub(super) fn model(
        &self,
        model: &Model,
        value: Value,
        location: &[String],
        issues: &mut Vec<ValidationIssue>,
    ) -> Option<Value> {
        let Value::Object(mut input) = value else {
            issues.push(issue(
                location,
                format!(
                    "Input should be a valid dictionary or instance of {}",
                    model.name
                ),
            ));
            return None;
        };
        if let Some(pre) = model.pre
            && let Err(message) = rules::pre(pre, &mut input)
        {
            issues.push(issue(location, value_error(&message)));
            return None;
        }
        let mut entries: Vec<(String, Option<Value>)> = input
            .into_iter()
            .map(|(key, value)| (key, Some(value)))
            .collect();
        let start = issues.len();
        let mut out = Map::new();
        for field in model.fields {
            let here = child(location, field.name);
            let raw = entries
                .iter_mut()
                .find(|(key, _)| key == field.name)
                .and_then(|(_, value)| value.take());
            let validated = match raw {
                Some(raw) => self.field(field, raw, &here, issues),
                None => {
                    let absent = self.absent(&field.absent);
                    if absent.is_none() {
                        issues.push(issue(&here, "Field required"));
                    }
                    absent
                }
            };
            if let Some(value) = validated {
                out.insert(field.name.to_owned(), value);
            }
        }
        if model.forbid || self.forbid_extras {
            for (key, value) in &entries {
                if value.is_some() {
                    issues.push(issue(
                        &child(location, key),
                        "Extra inputs are not permitted",
                    ));
                }
            }
        }
        if issues.len() > start {
            return None;
        }
        for check in model.checks {
            if let Err(message) = rules::model_check(*check, &out) {
                issues.push(issue(location, value_error(&message)));
                return None;
            }
        }
        Some(Value::Object(out))
    }

    fn absent(&self, absent: &Absent) -> Option<Value> {
        Some(match absent {
            Absent::Required => return None,
            Absent::Null => Value::Null,
            Absent::Bool(flag) => Value::Bool(*flag),
            Absent::Str(text) => Value::from(*text),
            Absent::Float(float) => python::float_value(*float),
            Absent::Strs(items) => Value::from(items.to_vec()),
            Absent::EmptyList => Value::Array(Vec::new()),
            Absent::EmptyDict => Value::Object(Map::new()),
            Absent::Empty(model) => {
                // Every field of a defaulted model has its own default, so this cannot refuse.
                self.model(model, Value::Object(Map::new()), &[], &mut Vec::new())?
            }
        })
    }

    fn field(
        &self,
        field: &Field,
        raw: Value,
        here: &[String],
        issues: &mut Vec<ValidationIssue>,
    ) -> Option<Value> {
        let raw = match field.coerce {
            None => raw,
            Some(coerce) => match rules::coerce(coerce, raw) {
                Ok(value) => value,
                Err(message) => {
                    issues.push(issue(here, value_error(&message)));
                    return None;
                }
            },
        };
        let value = self.value(&field.ty, raw, here, issues)?;
        match field.check {
            None => Some(value),
            Some(FieldCheck::MessageProtocols) => self.message_protocols(value, here, issues),
            Some(check) => match rules::field_check(check, field.name, value) {
                Ok(value) => Some(value),
                Err(message) => {
                    issues.push(issue(here, value_error(&message)));
                    None
                }
            },
        }
    }

    fn value(
        &self,
        ty: &Ty,
        value: Value,
        here: &[String],
        issues: &mut Vec<ValidationIssue>,
    ) -> Option<Value> {
        let checked: Result<Value, String> = match ty {
            Ty::Str => string(value),
            Ty::StrMin1 => string(value).and_then(|text| {
                if text.as_str() == Some("") {
                    Err("String should have at least 1 character".to_owned())
                } else {
                    Ok(text)
                }
            }),
            Ty::StrictBool => match value {
                Value::Bool(_) => Ok(value),
                _ => Err("Input should be a valid boolean".to_owned()),
            },
            Ty::LaxBool => python::lax_bool(&value).map(Value::Bool),
            Ty::LaxFloat => python::lax_float(&value),
            Ty::PositiveInt => python::lax_int(&value).and_then(positive),
            Ty::Literal(allowed) => match value.as_str() {
                Some(text) if allowed.contains(&text) => Ok(value),
                _ => Err(literal_message(allowed)),
            },
            Ty::List(item) => return self.list(item, false, value, here, issues),
            Ty::ListMin1(item) => return self.list(item, true, value, here, issues),
            Ty::Dict => match value {
                Value::Object(_) => Ok(value),
                _ => Err("Input should be a valid dictionary".to_owned()),
            },
            Ty::DictOf(item) => return self.dict_of(item, value, here, issues),
            Ty::Optional(_) if value.is_null() => Ok(value),
            Ty::Optional(inner) => return self.value(inner, value, here, issues),
            Ty::Model(model) => return self.model(model, value, here, issues),
            Ty::ListOrAll => return self.list_or_all(value, here, issues),
        };
        checked
            .map_err(|message| issues.push(issue(here, message)))
            .ok()
    }

    fn list(
        &self,
        item: &Ty,
        nonempty: bool,
        value: Value,
        here: &[String],
        issues: &mut Vec<ValidationIssue>,
    ) -> Option<Value> {
        let Value::Array(items) = value else {
            issues.push(issue(here, "Input should be a valid list"));
            return None;
        };
        let start = issues.len();
        let out: Vec<Value> = items
            .into_iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                self.value(item, entry, &child(here, &index.to_string()), issues)
            })
            .collect();
        if issues.len() > start {
            return None;
        }
        if nonempty && out.is_empty() {
            issues.push(issue(
                here,
                "List should have at least 1 item after validation, not 0",
            ));
            return None;
        }
        Some(Value::Array(out))
    }

    fn dict_of(
        &self,
        item: &Ty,
        value: Value,
        here: &[String],
        issues: &mut Vec<ValidationIssue>,
    ) -> Option<Value> {
        let Value::Object(entries) = value else {
            issues.push(issue(here, "Input should be a valid dictionary"));
            return None;
        };
        let start = issues.len();
        let mut out = Map::new();
        for (key, entry) in entries {
            if let Some(entry) = self.value(item, entry, &child(here, &key), issues) {
                out.insert(key, entry);
            }
        }
        (issues.len() == start).then_some(Value::Object(out))
    }

    /// pydantic's smart union reports each member's errors under its own tag.
    fn list_or_all(
        &self,
        value: Value,
        here: &[String],
        issues: &mut Vec<ValidationIssue>,
    ) -> Option<Value> {
        if value.as_str() == Some("all") {
            return Some(value);
        }
        let list = self.list(&Ty::Str, false, value, &child(here, "list[str]"), issues);
        if list.is_none() {
            issues.push(issue(
                &child(here, "literal['all']"),
                "Input should be 'all'",
            ));
        }
        list
    }

    /// Each `advance_seat` handler's protocol validates as `SeatMessageProtocol`; the first
    /// refusal stops the check and reports under this field.
    fn message_protocols(
        &self,
        handlers: Value,
        here: &[String],
        issues: &mut Vec<ValidationIssue>,
    ) -> Option<Value> {
        let protocol_engine = Engine {
            forbid_extras: false,
        };
        for handler in handlers.as_array().into_iter().flatten() {
            if handler.get("action").and_then(Value::as_str) != Some("advance_seat") {
                continue;
            }
            let protocol = handler.get("protocol").cloned().unwrap_or(Value::Null);
            protocol_engine.model(&PROTOCOL, protocol, here, issues)?;
        }
        Some(handlers)
    }
}

fn string(value: Value) -> Result<Value, String> {
    match value {
        Value::String(_) => Ok(value),
        _ => Err("Input should be a valid string".to_owned()),
    }
}

fn positive(int: i128) -> Result<Value, String> {
    if int <= 0 {
        return Err("Input should be greater than 0".to_owned());
    }
    u64::try_from(int)
        .map(Value::from)
        .map_err(|_| "Input should be a valid integer".to_owned())
}

/// pydantic's literal message: `'a'`, `'a' or 'b'`, `'a', 'b' or 'c'`.
fn literal_message(allowed: &[&str]) -> String {
    let quoted: Vec<String> = allowed.iter().map(|item| python::repr(item)).collect();
    let joined = match quoted.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => String::new(),
    };
    format!("Input should be {joined}")
}
