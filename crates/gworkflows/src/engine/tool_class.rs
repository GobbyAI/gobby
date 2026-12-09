//! The pass-facing tool-class input (ruling 15). Which tools are operator tools is supplied by
//! the caller; this crate holds no tool-name list.

use std::collections::HashSet;
use std::sync::Arc;

use crate::condition::value::{Value, truthy};
use crate::condition::{Args, HelperError};

/// Tool classes the gateway declares, read by `is_operator_tool` and by enforcement (pair 4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolClassPolicy {
    operator_tools: HashSet<Arc<str>>,
}

impl ToolClassPolicy {
    pub fn new(operator_tools: impl IntoIterator<Item = impl Into<Arc<str>>>) -> Self {
        Self {
            operator_tools: operator_tools.into_iter().map(Into::into).collect(),
        }
    }

    /// Python `is_operator_tool` (`src/gobby/workflows/enforcement/blocking.py:261`): a
    /// missing or empty name is not an operator tool.
    pub fn is_operator_tool(&self, tool_name: Option<&str>) -> bool {
        tool_name.is_some_and(|name| !name.is_empty() && self.operator_tools.contains(name))
    }

    /// The condition helper over this policy: one positional argument, a string or None.
    pub fn call(&self, args: &Args) -> Result<Value, HelperError> {
        if !args.keywords.is_empty() || args.positional.len() != 1 {
            return Err(HelperError::Exception);
        }
        let name = &args.positional[0];
        // `tool_name in OPERATOR_TOOLS if tool_name else False`: a falsy argument is false
        // before the set lookup, which raises for an unhashable value.
        if !truthy(name) {
            return Ok(Value::Bool(false));
        }
        match name {
            Value::Str(name) => Ok(Value::Bool(self.is_operator_tool(Some(name)))),
            Value::List(_) | Value::Dict(_) | Value::View(_) => Err(HelperError::Exception),
            _ => Ok(Value::Bool(false)),
        }
    }
}
