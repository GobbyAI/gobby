//! The model and context window a transcript shows, reconciled with the session's own. Ported
//! from Python's `reconcile_model_context` (llm/context_windows.py) and the window rules of
//! sessions/context_usage.py.

use std::collections::HashMap;

use gobby_core::admission::py_strip;
use serde_json::{Map, Value};

use crate::detail::{agy_family, long_context_marker, lookup_id, positive_int};
use crate::transcript_processing::ModelWindows;

const LONG_CONTEXT: i32 = 1_000_000;
const GPT_OSS_WINDOW: i32 = 131_072;

/// The window lookup, asked once per provider and model.
pub(crate) struct WindowRules<'a> {
    windows: &'a dyn ModelWindows,
    answers: HashMap<(String, String), Option<i32>>,
}

impl<'a> WindowRules<'a> {
    pub(crate) fn new(windows: &'a dyn ModelWindows) -> Self {
        Self {
            windows,
            answers: HashMap::new(),
        }
    }

    /// Python's `resolve_context_window`: a reported window wins over the lookup, and a
    /// long-context marker raises either one.
    async fn resolve(
        &mut self,
        provider: &str,
        model: Option<&str>,
        reported: Option<i32>,
    ) -> Option<i32> {
        let model = model.filter(|model| !py_strip(model).is_empty())?;
        let window = match reported {
            Some(window) => window,
            None => self.look_up(provider, model).await?,
        };
        Some(match long_context_marker(py_strip(model)) {
            Some(_) => window.max(LONG_CONTEXT),
            None => window,
        })
    }

    async fn look_up(&mut self, provider: &str, model: &str) -> Option<i32> {
        let key = (py_strip(provider).to_lowercase(), model.to_owned());
        if let Some(answer) = self.answers.get(&key) {
            return *answer;
        }
        let answer = self.windows.context_window(&key.0, &key.1).await;
        let answer = answer.filter(|window| *window > 0);
        self.answers.insert(key, answer);
        answer
    }

    /// The window of a message, for the session and its event.
    pub(crate) async fn of_message(
        &mut self,
        provider: &str,
        model: Option<&str>,
        reported: Option<i32>,
    ) -> Option<i32> {
        self.resolve(provider, model, reported).await.or(reported)
    }

    /// The window of a context snapshot. AGY also runs models of other families.
    pub(crate) async fn of_snapshot(
        &mut self,
        source: &str,
        model: Option<&str>,
        reported: Option<i32>,
    ) -> Option<i32> {
        let window = self.resolve(source, model, reported).await;
        if window.is_some() || source != "agy" {
            return window.or(reported);
        }
        let family = agy_family(model?);
        if family.starts_with("gemini-") {
            return self.resolve("agy", Some(&family), None).await;
        }
        if family.starts_with("claude-") {
            return self.resolve("claude", Some(&family), None).await;
        }
        family.starts_with("gpt-oss-").then_some(GPT_OSS_WINDOW)
    }
}

/// Python's `reconcile_observed_model`: a `<placeholder>` names no model, and the session's
/// model keeps its long-context marker when the transcript names the same model without it.
pub(crate) fn reconcile_model(existing: Option<&str>, observed: Option<&str>) -> Option<String> {
    let named = |model: Option<&str>| {
        model
            .map(py_strip)
            .filter(|model| !model.is_empty())
            .filter(|model| !(model.starts_with('<') && model.ends_with('>')))
            .map(str::to_owned)
    };
    match (named(existing), named(observed)) {
        (Some(existing), Some(observed))
            if long_context_marker(&existing).is_none()
                || lookup_id(&existing) != lookup_id(&observed) =>
        {
            Some(observed)
        }
        (existing, observed) => existing.or(observed),
    }
}

/// Python's `context_window_from_raw_message`.
pub(crate) fn reported_window(raw: &Map<String, Value>) -> Option<i32> {
    [
        "context_window",
        "contextWindow",
        "context_window_size",
        "contextWindowSize",
        "model_context_window",
        "modelContextWindow",
        "total_context_tokens",
        "totalContextTokens",
    ]
    .into_iter()
    .find_map(|key| positive_int(raw.get(key)?))
    .or_else(|| {
        [
            "payload",
            "info",
            "usage",
            "tokenUsage",
            "token_usage",
            "params",
            "update",
        ]
        .into_iter()
        .find_map(|key| reported_window(raw.get(key)?.as_object()?))
    })
}

#[cfg(test)]
mod tests {
    use gobby_core::route_family::BoxFut;

    use super::*;

    struct Unknown;

    impl ModelWindows for Unknown {
        fn context_window<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, Option<i32>> {
            Box::pin(async { None })
        }
    }

    #[tokio::test]
    async fn a_reported_window_needs_a_model_only_for_agy() {
        let mut rules = WindowRules::new(&Unknown);
        for (source, model, reported, expected) in [
            ("agy", None, Some(5), None),
            ("agy", Some("Gemini 3 Pro (High)"), Some(5), Some(5)),
            (
                "agy",
                Some("GPT-OSS 120B (Medium)"),
                None,
                Some(GPT_OSS_WINDOW),
            ),
            ("grok", None, Some(5), Some(5)),
        ] {
            let window = rules.of_snapshot(source, model, reported).await;
            assert_eq!(window, expected, "{source} {model:?}");
        }
    }
}
