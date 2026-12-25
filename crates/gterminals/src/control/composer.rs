use std::collections::HashSet;

use serde_json::Value;

use crate::composer_ledger::{Edit, EditSummary, InputEffect};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerInput {
    pub effect: InputEffect,
    edits: Option<Option<Vec<Edit>>>,
}

impl ComposerInput {
    pub(super) fn decode(value: &Value) -> Self {
        let effect = match value.get("effect").and_then(Value::as_str) {
            Some("control") => InputEffect::Control,
            Some("cursor") => InputEffect::Cursor,
            _ => InputEffect::Edit,
        };
        Self {
            effect,
            edits: value.get("edits").map(|edits| decode_edits(edits, value)),
        }
    }

    pub fn edits(&self) -> EditSummary<'_> {
        match &self.edits {
            None => EditSummary::Absent,
            Some(None) => EditSummary::Unknown,
            Some(Some(edits)) => EditSummary::Known(edits),
        }
    }
}

fn decode_edits(value: &Value, event: &Value) -> Option<Vec<Edit>> {
    let edits = value.as_array()?;
    if edits.is_empty() || edits.len() > 128 {
        return None;
    }
    let edits = edits
        .iter()
        .map(|edit| {
            let count = u32::try_from(edit.get("count")?.as_u64()?).ok()?;
            if !(1..=4 * 1024 * 1024).contains(&count) {
                return None;
            }
            match edit.get("op")?.as_str()? {
                "insert" => Some(Edit::Insert(count)),
                "backspace" => Some(Edit::EraseLeft(count)),
                "submit" if count == 1 => Some(Edit::Submit),
                _ => None,
            }
        })
        .collect::<Option<Vec<_>>>()?;
    (edits.contains(&Edit::Submit) == (event["submit"].as_bool() == Some(true))).then_some(edits)
}

pub(super) fn decode_gap(
    proof: Option<&Value>,
    since: Option<u64>,
    through: u64,
) -> Option<Vec<String>> {
    let proof = proof?;
    let since = since?;
    let changed = proof.get("changed")?.as_array()?;
    if since >= through
        || proof.get("since")?.as_u64()? != since
        || proof.get("through")?.as_u64()? != through
        || u64::try_from(changed.len()).ok()? > through - since
    {
        return None;
    }
    let mut unique = HashSet::with_capacity(changed.len());
    changed
        .iter()
        .map(|item| {
            let id = item.as_str()?;
            (!id.is_empty() && unique.insert(id)).then(|| id.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_a_complete_composer_gap_interval_is_accepted() {
        let proof = json!({"since": 9, "through": 11, "changed": ["first", "second"]});
        assert_eq!(
            decode_gap(Some(&proof), Some(9), 11),
            Some(vec!["first".into(), "second".into()])
        );
        assert_eq!(decode_gap(Some(&proof), Some(10), 11), None);
        assert_eq!(decode_gap(Some(&proof), Some(9), 12), None);
        for changed in [
            json!(["same", "same"]),
            json!([""]),
            json!([1]),
            json!(["a", "b", "c"]),
        ] {
            let malformed = json!({"since": 9, "through": 11, "changed": changed});
            assert_eq!(decode_gap(Some(&malformed), Some(9), 11), None);
        }
        let no_changes = json!({"since": 9, "through": 11, "changed": []});
        assert_eq!(decode_gap(Some(&no_changes), Some(9), 11), Some(Vec::new()));
    }

    #[test]
    fn input_edit_proof_distinguishes_unknown_effects_from_known_edits() {
        let event = json!({"effect":"edit", "submit":false, "edits":[{"op":"insert","count":3}]});
        assert!(matches!(
            ComposerInput::decode(&event).edits(),
            EditSummary::Known([Edit::Insert(3)])
        ));
        let event = json!({"effect":"edit", "submit":false, "edits":[{"op":"submit","count":1}]});
        assert!(matches!(
            ComposerInput::decode(&event).edits(),
            EditSummary::Unknown
        ));
    }
}
