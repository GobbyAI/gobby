//! Which loaded rules apply to this event (`rule_selection.py`), and which effects the event
//! selects (`_effect_matches_event`).

use serde_json::{Map, Value as Json, json};

use crate::definitions::EffectType;
use crate::matching::selectors::{
    RuleFacts, Selection, agent_scope_matches, binds_named_definition,
};
use crate::matching::{CommandPatterns, command_patterns_match};
use crate::normalize::{
    call_tool_arguments_refusal, canonical_call_tool_input, is_non_object_tool_input,
    is_shell_tool, tool_input_error,
};

use super::compiled::{CompiledEffect, CompiledRule, PatternSlot};
use super::injected_text::truthy;
use super::lifecycle::is_gobby_call_tool;

/// Active rules (`_filter_by_active_rules`, rule_selection.py:110-139) whose audience, agent
/// scope and rule-level tools admit this event. Mandatory rules are always active; a resolved
/// agent adds the rules its selection matches; with none resolved, an unbound session adds the
/// rules tagged `default` and a named one adds nothing.
pub(super) fn selected(
    rule: &CompiledRule,
    data: &Map<String, Json>,
    variables: &Map<String, Json>,
    is_spawned_agent: bool,
    agent: Option<&Selection<'_>>,
) -> bool {
    let agent_type = variables.get("_agent_type").and_then(Json::as_str);
    let active = rule.body.mandatory
        || match agent {
            Some(selection) => selection.matches_rule(&RuleFacts {
                name: &rule.name,
                source: &rule.source,
                tags: &rule.tags,
                definition: &rule.definition,
            }),
            None => {
                !binds_named_definition(agent_type) && rule.tags.iter().any(|tag| tag == "default")
            }
        };
    active
        && audience_matches(
            rule.body.audience.as_deref(),
            variables.get("_audience").and_then(Json::as_str),
            agent_type,
            is_spawned_agent,
        )
        && agent_scope_matches(rule.body.agent_scope.as_deref(), agent_type)
        && rule_tools_match(rule.body.tools.as_deref(), data)
}

fn audience_matches(
    audience: Option<&str>,
    declared: Option<&str>,
    agent_type: Option<&str>,
    is_spawned_agent: bool,
) -> bool {
    let Some(audience) = audience.filter(|audience| *audience != "all") else {
        return true;
    };
    if Some(audience) == declared || Some(audience) == agent_type {
        return true;
    }
    match audience {
        "autonomous" => is_spawned_agent || agent_type == Some("autonomous"),
        "interactive" => {
            !is_spawned_agent && matches!(agent_type, None | Some("default" | "interactive"))
        }
        _ => false,
    }
}

fn rule_tools_match(tools: Option<&[String]>, data: &Map<String, Json>) -> bool {
    let Some(tools) = tools.filter(|tools| !tools.is_empty()) else {
        return true;
    };
    data.get("tool_name")
        .and_then(Json::as_str)
        .is_some_and(|name| tools.iter().any(|tool| tool == name))
}

/// The event's own tool input, when it is an object: what the command selector and an input
/// rewrite read (effects.py:384-389, evaluation.py:202-206). `arguments` is never read here.
pub(super) fn event_tool_input(data: &Map<String, Json>) -> Option<&Map<String, Json>> {
    data.get("tool_input").and_then(Json::as_object)
}

/// The input rule conditions and the target task read: the first of `tool_input` and
/// `arguments` that carries anything, when it is an object, and `None` (read as `{}`)
/// otherwise (`tool_input or arguments or {}`, templating.py:222-224, event_utils.py:61-63).
pub(super) fn tool_input(data: &Map<String, Json>) -> Option<&Map<String, Json>> {
    ["tool_input", "arguments"]
        .into_iter()
        .filter_map(|field| data.get(field))
        .find(|value| truthy(value))
        .and_then(Json::as_object)
}

/// The tool input rule conditions read (`_rule_tool_input`, templating.py:213-251), or `None`
/// when normalization marked it unavailable or it is a non-object: Python then hands
/// conditions an `UnavailableToolInput` whose every read raises, and a rule naming
/// `tool_input` fails closed for block effects and open for others. A proxied `call_tool`
/// shows its target's arguments with the routing pair overlaid, or, when the proxy refuses
/// them, the wrapper without them plus a typed `call_tool_arguments_error`.
pub(super) fn rule_tool_input(data: &Map<String, Json>) -> Option<Map<String, Json>> {
    if tool_input_error(data).is_some()
        || data.get("tool_input").is_some_and(is_non_object_tool_input)
    {
        return None;
    }
    let raw = tool_input(data).cloned().unwrap_or_default();
    let name = data.get("tool_name").and_then(Json::as_str);
    if !name.is_some_and(is_gobby_call_tool) {
        return Some(raw);
    }
    let wrapper = canonical_call_tool_input(&raw);
    if let Some((field, code)) = call_tool_arguments_refusal(&raw) {
        let mut input: Map<String, Json> = wrapper
            .into_iter()
            .filter(|(key, _)| key != "arguments" && key != "args")
            .collect();
        input.insert(
            "call_tool_arguments_error".to_owned(),
            json!({"field": field, "code": code}),
        );
        return Some(input);
    }
    Some(match wrapper.get("arguments") {
        Some(Json::Object(inner)) => {
            let mut input = inner.clone();
            for field in ["server_name", "tool_name"] {
                if let Some(value) = wrapper.get(field) {
                    input.insert(field.to_owned(), value.clone());
                }
            }
            input
        }
        _ => wrapper,
    })
}

/// `_effect_matches_event`: the effect's tool, MCP tool and command selectors.
pub(super) fn effect_matches_event(effect: &CompiledEffect, data: &Map<String, Json>) -> bool {
    let declared = &effect.effect;
    let tools = declared.tools.as_deref().filter(|tools| !tools.is_empty());
    let mcp_tools = declared
        .mcp_tools
        .as_deref()
        .filter(|tools| !tools.is_empty());
    if tools.is_none() && mcp_tools.is_none() {
        return command_selects(effect, data);
    }
    let text = |key: &str| data.get(key).and_then(Json::as_str);
    if let (Some(tools), Some(name)) = (tools, text("tool_name")) {
        let shell = is_shell_tool(name);
        if tools.iter().any(|tool| tool == name)
            || (shell && tools.iter().any(|tool| is_shell_tool(tool)))
        {
            return !shell || command_selects(effect, data);
        }
    }
    if let (Some(patterns), Some(tool)) = (mcp_tools, text("mcp_tool")) {
        let server = text("mcp_server").or_else(|| text("server_name"));
        return patterns
            .iter()
            .any(|pattern| match pattern.split_once(':') {
                Some((pattern_server, pattern_tool)) => {
                    Some(pattern_server) == server && (pattern_tool == "*" || pattern_tool == tool)
                }
                None => pattern == tool,
            });
    }
    false
}

/// The command selector. A refused `command_pattern` selects (it fails closed); a refused
/// `command_not_pattern` exempts nothing, so an unresolved pattern never grants authority.
fn command_selects(effect: &CompiledEffect, data: &Map<String, Json>) -> bool {
    let command = match event_tool_input(data).and_then(|input| input.get("command")) {
        Some(command) => Some(command),
        None => data.get("command"),
    };
    let Some(command) = command.and_then(Json::as_str) else {
        return true;
    };
    let pattern = match &effect.command_pattern {
        PatternSlot::Absent => return true,
        PatternSlot::Refused => return true,
        PatternSlot::Ready(pattern) => &**pattern,
    };
    let not_pattern = match &effect.command_not_pattern {
        PatternSlot::Ready(pattern) => Some(&**pattern),
        PatternSlot::Absent | PatternSlot::Refused => None,
    };
    let patterns = CommandPatterns {
        pattern: Some(pattern),
        not_pattern,
        mask_quoted: effect.effect.mask_quoted,
        resolve_uv_run: effect.effect.resolve_uv_run,
    };
    match command_patterns_match(command, &patterns) {
        Ok(selection) => selection.selects(),
        // A search that cannot finish keeps a block in force and applies nothing else.
        Err(_) => effect.effect.effect_type == EffectType::Block,
    }
}
