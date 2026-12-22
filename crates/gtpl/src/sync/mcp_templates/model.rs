use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde_json::{Map, Value, json};

use crate::agent_model::python::{repr, strip};

pub(super) type TextMap = BTreeMap<String, String>;
pub(super) const SECRET_REF_PREFIX: &str = "$secret:";

pub(super) struct Template {
    pub name: String,
    pub enabled: bool,
    pub override_bundled: bool,
    version: Value,
    pub(super) description: String,
    config: Config,
    pub params: Vec<Param>,
    require_one_of: Vec<Vec<String>>,
    require_when: Vec<RequireWhen>,
    browser_policy: Option<Value>,
    runtime_launch: Option<Value>,
}

pub(super) struct Param {
    pub name: String,
    pub env: Option<String>,
    pub arg_flag: Option<String>,
    required: bool,
    secret: bool,
    default: Option<String>,
    default_secret: Option<String>,
    choices: Vec<String>,
    env_values: TextMap,
    description: String,
}

struct RequireWhen {
    param: String,
    equals: String,
    requires: Vec<String>,
}

/// Expanded MCP transport fields, with credential references still unresolved.
#[derive(Clone, PartialEq)]
pub struct Config {
    pub transport: String,
    pub url: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: TextMap,
    pub headers: TextMap,
    pub connect_timeout: f64,
    pub runtime_hook: Option<String>,
}

/// Declared process configuration metadata, borrowed from a stored template definition.
pub struct LaunchConfig<'a> {
    pub argument: &'a str,
    pub source: LaunchConfigSource<'a>,
}

/// The declared source for a launch configuration file.
pub enum LaunchConfigSource<'a> {
    Content(&'a Map<String, Value>),
    Path(&'a str),
}

/// The public face of a stored template definition, as a template listing shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct TemplateView {
    pub description: String,
    pub params: Vec<ParamView>,
}

/// The public fields of one declared parameter. Defaults and per-choice values stay out.
#[derive(Clone, Debug, PartialEq)]
pub struct ParamView {
    pub name: String,
    pub required: bool,
    pub secret: bool,
    pub env: Option<String>,
    pub arg_flag: Option<String>,
    pub choices: Vec<String>,
    pub description: String,
}

/// Parses `definition` as a stored template is parsed and returns its public view, or the
/// parse failure.
pub fn template_view(definition: &Value) -> Result<TemplateView, String> {
    let _ = definition;
    Err("template_view is not implemented".to_owned())
}

/// Reads a stored `runtime_launch` declaration without performing launch or file I/O.
pub fn runtime_launch_config(
    declaration: Option<&Value>,
) -> Result<Option<LaunchConfig<'_>>, &'static str> {
    let Some(declaration) = declaration else {
        return Ok(None);
    };
    let launch = declaration
        .as_object()
        .filter(|launch| launch.len() == 1)
        .ok_or("runtime_launch must contain only config_file")?;
    let config = launch
        .get("config_file")
        .and_then(Value::as_object)
        .ok_or("runtime_launch.config_file must be an object")?;
    let argument = config
        .get("argument")
        .and_then(Value::as_str)
        .filter(|argument| {
            argument
                .strip_prefix("--")
                .or_else(|| argument.strip_prefix('-'))
                .is_some_and(|name| {
                    name.as_bytes()
                        .first()
                        .is_some_and(u8::is_ascii_alphanumeric)
                        && name
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                })
        })
        .ok_or("runtime_launch.config_file.argument must be a flag without a value")?;
    if config.len() != 2 {
        return Err(
            "runtime_launch.config_file requires argument and exactly one of content or path",
        );
    }
    let source = match (config.get("content"), config.get("path")) {
        (Some(Value::Object(content)), None) => LaunchConfigSource::Content(content),
        (None, Some(Value::String(path)))
            if !path.trim().is_empty() && !path.chars().any(char::is_control) =>
        {
            LaunchConfigSource::Path(path)
        }
        _ => return Err("runtime_launch.config_file requires object content or a nonblank path"),
    };
    Ok(Some(LaunchConfig { argument, source }))
}

impl Template {
    pub(super) fn parse(data: &Value) -> Result<Self, String> {
        let fields = data
            .as_object()
            .ok_or("Template definition must be a mapping")?;
        let name = text(fields, "name", "name")?;
        if name.is_empty() {
            return Err("Template name must be a non-empty string".to_owned());
        }
        let description = optional_text(fields, "description", "description")?.unwrap_or_default();
        let version = field(fields, "version");
        if !(version.is_i64() || version.is_u64()) {
            return Err("version must be an integer".to_owned());
        }
        let transport = text(fields, "transport", "transport")?;
        let command = optional_text(fields, "command", "command")?;
        let url = optional_text(fields, "url", "url")?;
        let args = strings(field(fields, "args"), "args")?;
        let env = string_map(field(fields, "env"), "env")?;
        let headers = string_map(field(fields, "headers"), "headers")?;
        let connect_timeout = match field(fields, "connect_timeout") {
            Value::Null => 30.0,
            value => value.as_f64().ok_or("connect_timeout must be a number")?,
        };
        let mut names = HashSet::new();
        let params = list(field(fields, "params"), "params")?
            .iter()
            .enumerate()
            .map(|(index, value)| Param::parse(value, index))
            .collect::<Result<Vec<_>, _>>()?;
        if params.iter().any(|param| !names.insert(&param.name)) {
            return Err("Template params must have unique names".to_owned());
        }
        let require_one_of = list(field(fields, "require_one_of"), "require_one_of")?
            .iter()
            .map(|group| strings(group, "require_one_of"))
            .collect::<Result<_, _>>()?;
        let require_when = list(field(fields, "require_when"), "require_when")?
            .iter()
            .enumerate()
            .map(|(index, value)| RequireWhen::parse(value, index))
            .collect::<Result<_, _>>()?;
        let runtime_hook = optional_text(fields, "runtime_hook", "runtime_hook")?;
        let override_bundled = boolean(fields, "override", "override", false)?;
        let enabled = boolean(fields, "enabled", "enabled", true)?;
        Ok(Self {
            name,
            enabled,
            override_bundled,
            version: version.clone(),
            description,
            config: Config {
                transport,
                url,
                command,
                args,
                env,
                headers,
                connect_timeout,
                runtime_hook,
            },
            params,
            require_one_of,
            require_when,
            browser_policy: fields.get("browser_policy").cloned(),
            runtime_launch: fields.get("runtime_launch").cloned(),
        })
    }

    pub(super) fn definition(&self) -> Value {
        let mut definition = json!({
            "name": self.name,
            "description": self.description,
            "version": self.version,
            "enabled": self.enabled,
            "transport": self.config.transport,
            "command": self.config.command,
            "args": self.config.args,
            "url": self.config.url,
            "env": self.config.env,
            "headers": self.config.headers,
            "connect_timeout": self.config.connect_timeout,
            "params": self.params.iter().map(Param::definition).collect::<Vec<_>>(),
            "require_one_of": self.require_one_of,
            "require_when": self.require_when.iter().map(|rule| json!({
                "param": rule.param, "equals": rule.equals, "requires": rule.requires,
            })).collect::<Vec<_>>(),
            "runtime_hook": self.config.runtime_hook,
            "override": self.override_bundled,
        });
        // Preserve declared metadata without interpreting it during publication.
        for (key, value) in [
            ("browser_policy", &self.browser_policy),
            ("runtime_launch", &self.runtime_launch),
        ] {
            if let Some(value) = value {
                definition[key] = value.clone();
            }
        }
        definition
    }

    pub(super) fn reference_names(&self, values: &TextMap) -> BTreeSet<String> {
        self.params
            .iter()
            .filter(|param| param.secret)
            .filter_map(|param| {
                if let Some(value) = values.get(&param.name) {
                    let value = strip(value);
                    let name = value.strip_prefix(SECRET_REF_PREFIX).unwrap_or(value);
                    return valid_secret_name(name).then(|| name.to_ascii_lowercase());
                }
                param
                    .default_secret
                    .as_deref()
                    .filter(|name| !name.is_empty())
                    .or(param.default.as_deref())
                    .map(secret_name)
            })
            .collect()
    }

    pub(super) fn expand(
        &self,
        values: &TextMap,
        existing: &HashSet<String>,
    ) -> Result<(Config, TextMap), String> {
        let unknown: Vec<_> = values
            .keys()
            .filter(|key| {
                !self
                    .params
                    .iter()
                    .any(|param| param.name.as_str() == key.as_str())
            })
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            let known = self
                .params
                .iter()
                .map(|param| param.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let known = if known.is_empty() { "(none)" } else { &known };
            return Err(format!(
                "Unknown parameter(s): {}. Known parameters: {known}",
                unknown.join(", ")
            ));
        }
        let mut resolved = TextMap::new();
        for param in &self.params {
            let value = param.resolve(values.get(&param.name), existing)?;
            if let Some(value) = value {
                resolved.insert(param.name.clone(), value);
            }
        }
        let required_by_when = self.validate_values(&resolved)?;
        let mut config = self.config.clone();
        for param in &self.params {
            let Some(value) = resolved.get(&param.name) else {
                continue;
            };
            if param.secret {
                let reference = secret_name(value);
                if !valid_secret_name(&reference) {
                    return Err(format!(
                        "Parameter '{}' has an invalid secret reference",
                        param.name
                    ));
                }
                if !param.required
                    && !required_by_when.contains(param.name.as_str())
                    && !existing.contains(&reference)
                {
                    continue;
                }
            }
            if let Some(key) = param.env.as_ref().filter(|key| !key.is_empty()) {
                let mapped = param.env_values.get(value).unwrap_or(value);
                config.env.insert(key.clone(), mapped.clone());
            }
            if let Some(flag) = param.arg_flag.as_ref().filter(|flag| !flag.is_empty()) {
                config.args.extend([flag.clone(), value.clone()]);
            }
        }
        config.validate()?;
        Ok((config, resolved))
    }

    fn validate_values<'a>(&'a self, values: &TextMap) -> Result<HashSet<&'a str>, String> {
        let mut errors = Vec::new();
        for param in &self.params {
            match values.get(&param.name) {
                None if param.required => {
                    errors.push(format!("Missing required parameter '{}'", param.name))
                }
                Some(value) if !param.choices.is_empty() && !param.choices.contains(value) => {
                    errors.push(format!(
                        "Parameter '{}' must be one of: {}",
                        param.name,
                        param.choices.join(", ")
                    ));
                }
                _ => {}
            }
        }
        for group in &self.require_one_of {
            if !group.iter().any(|name| values.contains_key(name)) {
                errors.push(format!("One of {} is required", group.join(", ")));
            }
        }
        let mut required = HashSet::new();
        for rule in &self.require_when {
            if values.get(&rule.param) != Some(&rule.equals) {
                continue;
            }
            for name in &rule.requires {
                required.insert(name.as_str());
                if !values.contains_key(name) {
                    errors.push(format!(
                        "Parameter '{name}' is required when {} is {}",
                        rule.param,
                        repr(&rule.equals)
                    ));
                }
            }
        }
        if errors.is_empty() {
            Ok(required)
        } else {
            Err(errors.join("; "))
        }
    }
}

impl Param {
    fn parse(value: &Value, index: usize) -> Result<Self, String> {
        let prefix = format!("params[{index}]");
        let fields = mapping(value, &prefix)?;
        let label = |key| format!("{prefix}.{key}");
        let name = text(fields, "name", &label("name"))?;
        let choices = strings(field(fields, "choices"), &label("choices"))?;
        let env_values = string_map(field(fields, "env_values"), &label("env_values"))?;
        if env_values.keys().any(|key| !choices.contains(key)) {
            return Err(format!("{prefix}.env_values keys must be declared choices"));
        }
        Ok(Self {
            name,
            env: optional_text(fields, "env", &label("env"))?,
            arg_flag: optional_text(fields, "arg_flag", &label("arg_flag"))?,
            required: boolean(fields, "required", &label("required"), false)?,
            secret: boolean(fields, "secret", &label("secret"), false)?,
            default: optional_text(fields, "default", &label("default"))?,
            default_secret: optional_text(fields, "default_secret", &label("default_secret"))?,
            choices,
            env_values,
            description: optional_text(fields, "description", &label("description"))?
                .unwrap_or_default(),
        })
    }

    fn definition(&self) -> Value {
        let mut fields = Map::from_iter([("name".to_owned(), json!(self.name))]);
        for (key, value) in [
            ("env", &self.env),
            ("arg_flag", &self.arg_flag),
            ("default", &self.default),
            ("default_secret", &self.default_secret),
        ] {
            if let Some(value) = value {
                fields.insert(key.to_owned(), json!(value));
            }
        }
        for (key, value) in [("required", self.required), ("secret", self.secret)] {
            if value {
                fields.insert(key.to_owned(), json!(true));
            }
        }
        if !self.choices.is_empty() {
            fields.insert("choices".to_owned(), json!(self.choices));
        }
        if !self.env_values.is_empty() {
            fields.insert("env_values".to_owned(), json!(self.env_values));
        }
        if !self.description.is_empty() {
            fields.insert("description".to_owned(), json!(self.description));
        }
        Value::Object(fields)
    }

    fn resolve(
        &self,
        value: Option<&String>,
        existing: &HashSet<String>,
    ) -> Result<Option<String>, String> {
        let Some(value) = value else {
            let default_secret = self
                .default_secret
                .as_deref()
                .filter(|name| self.secret && !name.is_empty());
            return Ok(default_secret
                .map(|name| format!("{SECRET_REF_PREFIX}{}", strip(name).to_lowercase()))
                .or_else(|| self.default.clone()));
        };
        if !self.secret {
            return Ok(Some(value.clone()));
        }
        let value = strip(value);
        let explicit = value.strip_prefix(SECRET_REF_PREFIX);
        let name = explicit.unwrap_or(value);
        let normalized = name.to_ascii_lowercase();
        if valid_secret_name(name) && (explicit.is_some() || existing.contains(&normalized)) {
            return Ok(Some(format!("{SECRET_REF_PREFIX}{normalized}")));
        }
        Err(format!(
            "Parameter '{}' must be a $secret:<name> reference or the name of an existing secret; write $secret:<name> for a secret that will be set later.",
            self.name
        ))
    }

    pub(super) fn default_reference_mismatch(&self, values: &TextMap) -> Option<&'static str> {
        let default = self
            .default_secret
            .as_deref()
            .filter(|name| self.secret && !name.is_empty())?;
        let value = values.get(&self.name)?;
        (secret_name(value) != strip(default).to_lowercase()).then_some(
            if self.env.as_ref().is_some_and(|key| !key.is_empty()) {
                "env"
            } else {
                "args"
            },
        )
    }
}

impl RequireWhen {
    fn parse(value: &Value, index: usize) -> Result<Self, String> {
        let prefix = format!("require_when[{index}]");
        let fields = mapping(value, &prefix)?;
        Ok(Self {
            param: text(fields, "param", &format!("{prefix}.param"))?,
            equals: text(fields, "equals", &format!("{prefix}.equals"))?,
            requires: strings(field(fields, "requires"), &format!("{prefix}.requires"))?,
        })
    }
}

impl Config {
    fn validate(&mut self) -> Result<(), String> {
        match self.transport.as_str() {
            "stdio" => {
                if self.command.as_ref().is_none_or(String::is_empty) {
                    return Err("stdio transport requires 'command' parameter".to_owned());
                }
            }
            "http" | "sse" | "websocket" => {
                let endpoint = self
                    .url
                    .as_deref()
                    .filter(|url| !url.is_empty())
                    .ok_or_else(|| {
                        format!("{} transport requires 'url' parameter", self.transport)
                    })?;
                self.url = Some(validate_endpoint(endpoint, &self.transport)?.to_owned());
            }
            _ => {
                return Err(
                    "Unsupported transport. Supported: http, sse, stdio, websocket".to_owned(),
                );
            }
        }
        if self.connect_timeout <= 0.0 {
            return Err("connect_timeout must be a positive number".to_owned());
        }
        Ok(())
    }
}

fn validate_endpoint<'a>(value: &'a str, transport: &str) -> Result<&'a str, String> {
    let value = strip(value);
    let (schemes, expected) = if transport == "websocket" {
        (["ws", "wss"], "ws/wss")
    } else {
        (["http", "https"], "http/https")
    };
    let (scheme, tail) = value.split_once(':').unwrap_or_default();
    let label = format!("{transport} transport URL");
    if !schemes
        .iter()
        .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
    {
        return Err(format!("{label} must use {expected}"));
    }
    let authority = tail
        .strip_prefix("//")
        .unwrap_or_default()
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    if authority.is_empty() || authority.chars().any(char::is_whitespace) {
        return Err(format!("{label} must include a valid host"));
    }
    if authority.contains('@') {
        return Err(format!(
            "{label} must not embed credentials; use api_key or $secret:NAME"
        ));
    }
    let parsed = url::Url::parse(value).map_err(|error| format!("{label} is invalid: {error}"))?;
    if parsed.host().is_none() {
        return Err(format!("{label} must include a valid host"));
    }
    Ok(value)
}

pub(super) fn secret_name(value: &str) -> String {
    let value = strip(value);
    strip(value.strip_prefix(SECRET_REF_PREFIX).unwrap_or(value)).to_lowercase()
}

fn valid_secret_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn field<'a>(fields: &'a Map<String, Value>, key: &str) -> &'a Value {
    fields.get(key).unwrap_or(&Value::Null)
}

fn mapping<'a>(value: &'a Value, label: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{label} must be a mapping"))
}

fn list<'a>(value: &'a Value, label: &str) -> Result<&'a [Value], String> {
    match value {
        Value::Null => Ok(&[]),
        Value::Array(values) => Ok(values),
        _ => Err(format!("{label} must be a list")),
    }
}

fn text(fields: &Map<String, Value>, key: &str, label: &str) -> Result<String, String> {
    optional_text(fields, key, label)?.ok_or_else(|| format!("{label} must be a string"))
}

fn optional_text(
    fields: &Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<Option<String>, String> {
    match field(fields, key) {
        Value::Null => Ok(None),
        Value::String(value) => Ok(Some(value.clone())),
        _ => Err(format!("{label} must be a string")),
    }
}

fn boolean(
    fields: &Map<String, Value>,
    key: &str,
    label: &str,
    default: bool,
) -> Result<bool, String> {
    match field(fields, key) {
        Value::Null => Ok(default),
        Value::Bool(value) => Ok(*value),
        _ => Err(format!("{label} must be a boolean")),
    }
}

pub(super) fn strings(value: &Value, label: &str) -> Result<Vec<String>, String> {
    list(value, label)?
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            entry
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("{label}[{index}] must be a string"))
        })
        .collect()
}

pub(super) fn string_map(value: &Value, label: &str) -> Result<TextMap, String> {
    if value.is_null() {
        return Ok(TextMap::new());
    }
    mapping(value, label)?
        .iter()
        .map(|(key, value)| {
            let value = value
                .as_str()
                .ok_or_else(|| format!("{label} keys and values must be strings"))?;
            Ok((key.clone(), value.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{LaunchConfigSource, Template, runtime_launch_config, validate_endpoint};
    use serde_json::json;

    #[test]
    fn mcp_template_definition_preserves_inert_metadata_fields() {
        let source = json!({
            "name": "synthetic",
            "version": 1,
            "transport": "stdio",
            "command": "synthetic-command",
            "browser_policy": {"denied_tools": ["synthetic-tool"]},
            "runtime_launch": {"config_file": {"argument": "--fixture-config", "content": {"label": "inert"}}},
        });
        let definition = Template::parse(&source).unwrap().definition();
        let config = runtime_launch_config(definition.get("runtime_launch"))
            .expect("valid declaration")
            .expect("inline config declaration");
        assert_eq!(config.argument, "--fixture-config");
        assert!(
            matches!(config.source, LaunchConfigSource::Content(content) if content.get("label") == Some(&json!("inert")))
        );
        let fields = ["browser_policy", "runtime_launch"];
        assert_eq!(
            fields.map(|key| definition.get(key)),
            fields.map(|key| source.get(key)),
        );
    }

    #[test]
    fn mcp_template_definition_preserves_runtime_launch_path() {
        let launch =
            json!({"config_file": {"argument": "--fixture-config", "path": "fixture.json"}});
        let source = json!({
            "name": "synthetic",
            "version": 1,
            "transport": "stdio",
            "command": "synthetic-command",
            "runtime_launch": launch,
        });
        let definition = Template::parse(&source).unwrap().definition();
        assert_eq!(definition["runtime_launch"], launch);
        let config = runtime_launch_config(definition.get("runtime_launch"))
            .expect("valid declaration")
            .expect("path config declaration");
        assert_eq!(config.argument, "--fixture-config");
        assert!(matches!(
            config.source,
            LaunchConfigSource::Path("fixture.json")
        ));
    }

    #[test]
    fn mcp_template_rejects_invalid_runtime_launch_declarations() {
        let invalid_declarations = [
            (
                "missing config source",
                json!({"config_file": {"argument": "--fixture-config"}}),
            ),
            (
                "ambiguous config source",
                json!({"config_file": {"argument": "--fixture-config", "content": {}, "path": "fixture.json"}}),
            ),
            ("missing argument", json!({"config_file": {"content": {}}})),
            (
                "argument includes a value",
                json!({"config_file": {"argument": "--fixture-config=other", "content": {}}}),
            ),
            (
                "blank path",
                json!({"config_file": {"argument": "--fixture-config", "path": " "}}),
            ),
            (
                "content must be an object",
                json!({"config_file": {"argument": "--fixture-config", "content": []}}),
            ),
            ("unknown launch declaration", json!({"other": {}})),
        ];
        for (case, declaration) in invalid_declarations {
            let source = json!({
                "name": "synthetic",
                "version": 1,
                "transport": "stdio",
                "command": "synthetic-command",
                "runtime_launch": declaration,
            });
            let definition = Template::parse(&source)
                .expect("metadata is inert at sync")
                .definition();
            assert_eq!(
                definition.get("runtime_launch"),
                source.get("runtime_launch"),
                "{case} remains in the stored definition"
            );
            assert!(
                runtime_launch_config(definition.get("runtime_launch")).is_err(),
                "{case} must fail launch configuration validation"
            );
        }
    }

    #[test]
    fn mcp_template_definition_omits_absent_metadata_fields() {
        let source = json!({
            "name": "synthetic",
            "version": 1,
            "transport": "stdio",
            "command": "synthetic-command",
        });
        let definition = Template::parse(&source).unwrap().definition();
        assert!(
            runtime_launch_config(definition.get("runtime_launch"))
                .expect("optional declaration")
                .is_none()
        );
        for key in ["browser_policy", "runtime_launch"] {
            assert!(definition.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn mcp_template_endpoints_require_a_transport_scheme_host_and_valid_port() {
        assert_eq!(
            validate_endpoint(" HTTPS://example.invalid:8443/mcp ", "http").unwrap(),
            "HTTPS://example.invalid:8443/mcp",
        );
        assert_eq!(
            validate_endpoint("wss://[::1]:8443/mcp", "websocket").unwrap(),
            "wss://[::1]:8443/mcp",
        );
        for (endpoint, transport) in [
            ("http:/example.invalid/mcp", "http"),
            ("http://bad host/mcp", "sse"),
            ("https://example.invalid:65536/mcp", "http"),
            ("http://@example.invalid/mcp", "sse"),
            ("wss://example.invalid/mcp", "sse"),
            ("https://example.invalid/mcp", "websocket"),
            ("http://example.invalid%00/mcp", "http"),
        ] {
            assert!(
                validate_endpoint(endpoint, transport).is_err(),
                "{endpoint} for {transport}"
            );
        }
    }
}
