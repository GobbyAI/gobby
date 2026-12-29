//! The receipt effects of a pass whose rendered answer carries mail.

use std::collections::HashSet;

use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::Value;

/// Joins the mail's effects to the pass's own, with each represented Grok context id once.
pub(super) fn merge_rendered_mail_effects(
    staged: &StagedEffects,
    mail: &StagedEffects,
) -> StagedEffects {
    let mut merged = staged.merge(mail);
    if let Some(mail_ids) = mail.grok_context_ids.as_ref().and_then(Value::as_array) {
        // Both the represented turn context and the rendered mail share this receipt.
        let represented_ids = staged
            .grok_context_ids
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        let mut seen = HashSet::new();
        let ids = represented_ids
            .chain(mail_ids)
            .filter_map(Value::as_str)
            .filter(|id| seen.insert(*id))
            .map(|id| Value::String(id.to_owned()))
            .collect();
        merged.grok_context_ids = Some(Value::Array(ids));
    }
    merged
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn rendered_grok_mail_keeps_represented_context_ids_in_order() {
        let staged = StagedEffects {
            grok_context_ids: Some(json!(["turn:second", "turn:first", "p2p:seen"])),
            ..Default::default()
        };
        let mail = StagedEffects {
            grok_context_ids: Some(json!(["p2p:new", "p2p:seen", "p2p:new"])),
            pending_message_ids: Some(json!(["new", "seen"])),
            ..Default::default()
        };

        let merged = merge_rendered_mail_effects(&staged, &mail);

        assert_eq!(
            merged.grok_context_ids,
            Some(json!(["turn:second", "turn:first", "p2p:seen", "p2p:new"]))
        );
        assert_eq!(merged.pending_message_ids, mail.pending_message_ids);
    }
}
