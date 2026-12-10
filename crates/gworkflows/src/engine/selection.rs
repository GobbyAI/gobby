//! Which loaded rules apply to this event (`rule_selection.py`), and which effects the event
//! selects (`_effect_matches_event`).

use std::borrow::Cow;

use serde_json::{Map, Value as Json};

use crate::definitions::EffectType;
use crate::matching::selectors::{
    RuleFacts, Selection, agent_scope_matches, binds_named_definition, parse_selector,
};
use crate::matching::{CommandPatterns, command_patterns_match};
use crate::normalize::is_shell_tool;

use super::compiled::{CompiledEffect, CompiledRule, PatternSlot};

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
            Some(selection) => without_source(selection).matches_rule(&RuleFacts {
                name: &rule.name,
                // Unread: `without_source` leaves no selector on this dimension.
                source: "",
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

/// The rule's stored source is not loaded yet, so a `source:` include or exclude selects
/// nothing rather than matching an invented value.
fn without_source<'a, 's>(selection: &'a Selection<'s>) -> Cow<'a, Selection<'s>> {
    let other = |selectors: &[&'s str]| -> Vec<&'s str> {
        selectors
            .iter()
            .copied()
            .filter(|selector| parse_selector(selector).0 != "source")
            .collect()
    };
    let sourced = |selectors: &[&str]| {
        selectors
            .iter()
            .any(|selector| parse_selector(selector).0 == "source")
    };
    if !sourced(&selection.include) && !sourced(&selection.exclude) {
        return Cow::Borrowed(selection);
    }
    Cow::Owned(Selection {
        include: other(&selection.include),
        exclude: other(&selection.exclude),
        ..selection.clone()
    })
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

/// The tool input the event carries: `tool_input`, else `arguments`, when it is an object.
pub(super) fn tool_input(data: &Map<String, Json>) -> Option<&Map<String, Json>> {
    data.get("tool_input")
        .and_then(Json::as_object)
        .or_else(|| data.get("arguments").and_then(Json::as_object))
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
    let command = match tool_input(data).and_then(|input| input.get("command")) {
        Some(command) => Some(command),
        None => data.get("command"),
    };
    let Some(command) = command.and_then(Json::as_str) else {
        return true;
    };
    let pattern = match &effect.command_pattern {
        PatternSlot::Absent => return true,
        PatternSlot::Refused => return true,
        PatternSlot::Ready(pattern) => pattern,
    };
    let not_pattern = match &effect.command_not_pattern {
        PatternSlot::Ready(pattern) => Some(pattern),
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
