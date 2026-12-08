use super::api::{self, ShellDialect, ShellParseError, ShellToken};
use super::fixture::{Call, Construct, Route, Vector, route};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub type Outcome = Result<Value, String>;

pub fn replay(vector: &Vector, dispatch: impl FnOnce(&str, &Call) -> Outcome) -> Outcome {
    if let Some(key) = vector.extra.keys().find(|&key| key != "metadata") {
        return Err(format!("unsupported lexical fixture field {key}"));
    }

    let mut call = resolve_call(&vector.input)?;
    for construct in &vector.construct {
        let value = call
            .args
            .get_mut(construct.index)
            .ok_or("construct index out of range")?;
        *value = construct_token(construct)?;
    }
    dispatch(&vector.entry, &call)
}

pub fn public(entry: &str, call: &Call) -> Outcome {
    let command = call
        .args
        .first()
        .and_then(Value::as_str)
        .ok_or("missing command")?;
    if call.args.len() != 1 {
        return Err("expected exactly one command".into());
    }
    match entry {
        "gobby.hooks._normalization_shell.scan_shell_command" => {
            let dialect = match call.kwargs.get("dialect") {
                None => ShellDialect::Bash,
                Some(value) if value == "bash" => ShellDialect::Bash,
                Some(value) if value == "zsh" => ShellDialect::Zsh,
                Some(_) => return Err("unsupported shell dialect".into()),
            };
            no_extra_keywords(call, "dialect")?;
            Ok(result(api::scan_shell_command(command, dialect), |scan| {
                json!({
                    "tokens": tokens(&scan.tokens),
                    "spans": scan.spans,
                    "heredocs": scan.heredocs.iter().map(|body| json!({
                        "text": body.text,
                        "quoted": body.quoted,
                        "terminated": body.terminated,
                        "opener": body.opener,
                        "start": body.start,
                        "end": body.end,
                    })).collect::<Vec<_>>(),
                })
            }))
        }
        "gobby.hooks._normalization_shell.tokenize_shell_command" => {
            no_extra_keywords(call, "heredoc_bodies")?;
            let Some(before) = call.kwargs.get("heredoc_bodies") else {
                return Ok(result(
                    api::tokenize_shell_command(command, None),
                    |value| tokens(&value),
                ));
            };
            let before: Vec<String> =
                serde_json::from_value(before.clone()).map_err(|err| err.to_string())?;
            let mut bodies = before.clone();
            Ok(result(
                api::tokenize_shell_command(command, Some(&mut bodies)),
                |value| {
                    if bodies == before {
                        tokens(&value)
                    } else {
                        json!({"result": tokens(&value), "mutated_args": {"heredoc_bodies": bodies}})
                    }
                },
            ))
        }
        "gobby.hooks._normalization_shell.extract_heredoc_bodies" => {
            no_extra_keywords(call, "")?;
            Ok(json!(api::extract_heredoc_bodies(command)))
        }
        _ => Err(format!("no public lexical dispatcher for {entry}")),
    }
}

pub fn assert_rows(vectors: &[Vector], owner: Route, dispatch: impl Fn(&str, &Call) -> Outcome) {
    let mut differences = Vec::new();
    let mut visited = 0;
    for vector in vectors.iter().filter(|v| route(&v.entry) == Some(owner)) {
        visited += 1;
        match replay(vector, &dispatch) {
            Ok(value) if value == vector.expect => {}
            Ok(_) => differences.push(format!("{}: result differs from Python", vector.id)),
            Err(error) => differences.push(format!("{}: {error}", vector.id)),
        }
    }
    assert!(visited > 0, "no rows for {owner:?}");
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

fn tokens(value: &[ShellToken]) -> Value {
    Value::Array(
        value
            .iter()
            .map(|token| json!({"value": token.value, "quoted": token.quoted}))
            .collect(),
    )
}

fn result<T>(value: Result<T, ShellParseError>, convert: impl FnOnce(T) -> Value) -> Value {
    match value {
        Ok(value) => convert(value),
        Err(_) => json!({"raised": "ValueError"}),
    }
}

fn no_extra_keywords(call: &Call, allowed: &str) -> Result<(), String> {
    if call.kwargs.keys().any(|keyword| keyword != allowed) {
        return Err(format!(
            "unexpected lexical keyword, expected at most {allowed:?}"
        ));
    }
    Ok(())
}

fn resolve_call(call: &Call) -> Result<Call, String> {
    Ok(Call {
        args: call.args.iter().map(resolve).collect::<Result<_, _>>()?,
        kwargs: call
            .kwargs
            .iter()
            .map(|(name, value)| Ok((name.clone(), resolve(value)?)))
            .collect::<Result<BTreeMap<_, _>, String>>()?,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Derived {
    entry: String,
    #[serde(default)]
    args: Vec<Value>,
    #[serde(default)]
    kwargs: BTreeMap<String, Value>,
    #[serde(default)]
    pick: Vec<Value>,
}

fn resolve(value: &Value) -> Outcome {
    let Some(spec) = value.get("from") else {
        return Ok(value.clone());
    };
    if value.as_object().is_none_or(|fields| fields.len() != 1) {
        return Err("malformed derived lexical argument".into());
    }
    let spec: Derived = serde_json::from_value(spec.clone()).map_err(|err| err.to_string())?;
    let call = resolve_call(&Call {
        args: spec.args,
        kwargs: spec.kwargs,
    })?;
    let value = public(&spec.entry, &call)?;
    let mut picked = &value;
    for step in &spec.pick {
        picked = if let Some(field) = step.as_str() {
            picked.get(field)
        } else if let Some(index) = step.as_u64().and_then(|index| usize::try_from(index).ok()) {
            picked.get(index)
        } else {
            None
        }
        .ok_or("derived lexical pick did not resolve")?;
    }
    Ok(picked.clone())
}

fn construct_token(spec: &Construct) -> Outcome {
    if spec.args.is_some() {
        return Err("positional lexical constructors are unsupported".into());
    }
    if spec.class != "gobby.hooks._normalization_shell.ShellToken" {
        return Err(format!("unsupported lexical constructor {}", spec.class));
    }
    match (&spec.data, &spec.items) {
        (Some(value), None) => token(value),
        (None, Some(items)) => items
            .iter()
            .map(token)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        _ => Err("lexical token needs exactly one constructor source".into()),
    }
}

fn token(value: &Value) -> Outcome {
    let word = value
        .get("value")
        .and_then(Value::as_str)
        .ok_or("token has no value")?;
    let quoted = value
        .get("quoted")
        .map_or(Some(false), Value::as_bool)
        .ok_or("invalid quote flag")?;
    Ok(json!({"value": word, "quoted": quoted}))
}
