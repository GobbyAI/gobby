//! ACP session state and capability tracking (`acp_session_state.py`).

use serde_json::{Map, Value, json};

const SESSION_CAPABILITY_KEYS: [(&str, &str); 5] = [
    ("list", "list"),
    ("resume", "resume"),
    ("close", "close"),
    ("delete", "delete"),
    ("additionalDirectories", "additional_directories"),
];

/// `extract_session_id`: sessionId/session_id, then nested session, then result.
pub(crate) fn extract_session_id(payload: &Value) -> Option<String> {
    let payload = payload.as_object()?;
    for key in ["sessionId", "session_id"] {
        if let Some(id) = payload
            .get(key)
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    ["session", "result"].iter().find_map(|key| {
        payload
            .get(*key)
            .filter(|nested| nested.is_object())
            .and_then(extract_session_id)
    })
}

/// `extract_session_infos`: entries from a `session/list` result or a bare list.
pub fn extract_session_infos(payload: &Value) -> Vec<Value> {
    let sessions = match payload {
        Value::Object(map) => map.get("sessions"),
        list @ Value::Array(_) => Some(list),
        _ => None,
    };
    match sessions {
        Some(Value::Array(items)) => items
            .iter()
            .filter(|item| item.is_object())
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// Mutable state derived from initialize and session responses.
#[derive(Default)]
pub(crate) struct SessionState {
    pub(crate) session_id: Option<String>,
    agent_capabilities: Map<String, Value>,
    session_capabilities: [bool; 5],
    /// The cwd sent with the current session request; the filesystem root fallback.
    pub(crate) session_cwd: Option<String>,
    /// Requested additional directories the provider accepted with the session.
    pub(crate) accepted_additional: Vec<String>,
}

impl SessionState {
    pub(crate) fn update_agent_capabilities(&mut self, capabilities: &Value) {
        self.agent_capabilities = capabilities.as_object().cloned().unwrap_or_default();
        let raw = self
            .agent_capabilities
            .get("sessionCapabilities")
            .and_then(Value::as_object);
        self.session_capabilities = SESSION_CAPABILITY_KEYS.map(|(wire, _)| {
            raw.is_some_and(|raw| !matches!(raw.get(wire), None | Some(Value::Null)))
        });
    }

    pub(crate) fn agent_capabilities(&self) -> &Map<String, Value> {
        &self.agent_capabilities
    }

    pub(crate) fn supports_load(&self) -> bool {
        self.agent_capabilities.get("loadSession") == Some(&Value::Bool(true))
    }

    pub(crate) fn supports(&self, internal_key: &str) -> bool {
        SESSION_CAPABILITY_KEYS
            .iter()
            .position(|(_, key)| *key == internal_key)
            .is_some_and(|index| self.session_capabilities[index])
    }

    /// Snake-case session capability flags, as an owned copy.
    pub(crate) fn capabilities_json(&self) -> Value {
        let mut map = Map::new();
        for ((_, key), supported) in SESSION_CAPABILITY_KEYS
            .iter()
            .zip(self.session_capabilities)
        {
            map.insert((*key).into(), json!(supported));
        }
        Value::Object(map)
    }

    pub(crate) fn update_session_info(
        &mut self,
        result: &Value,
        fallback_session_id: Option<&str>,
    ) {
        self.session_id =
            extract_session_id(result).or_else(|| fallback_session_id.map(str::to_owned));
    }

    pub(crate) fn clear_session(&mut self) {
        self.session_id = None;
        self.accepted_additional.clear();
    }

    pub(crate) fn reset(&mut self) {
        self.clear_session();
        self.session_cwd = None;
        self.agent_capabilities = Map::new();
        self.session_capabilities = [false; 5];
    }
}
