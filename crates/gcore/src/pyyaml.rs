//! Shared block YAML serialization for JSON-shaped documents.

use crate::json::Json;

/// Mapping order requested by the exporting document family.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyOrder {
    Insertion,
    Sorted,
}

/// Emit block YAML preserving scalar types and the requested mapping order.
pub fn safe_dump(_value: &Json, _order: KeyOrder) -> String {
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_yaml_preserves_document_order_and_scalar_types() {
        let value = Json::parse(r#"{"zeta":{"word":"yes","number":"0123","empty":null},"alpha":["Café","second line\nthird line"]}"#).unwrap();
        let insertion = safe_dump(&value, KeyOrder::Insertion);
        assert_eq!(
            insertion,
            "zeta:\n  word: 'yes'\n  number: '0123'\n  empty: null\nalpha:\n- \"Caf\\xE9\"\n- 'second line\n\n  third line'\n"
        );
        let sorted = safe_dump(&value, KeyOrder::Sorted);
        assert_eq!(
            sorted,
            "alpha:\n- \"Caf\\xE9\"\n- 'second line\n\n  third line'\nzeta:\n  empty: null\n  number: '0123'\n  word: 'yes'\n"
        );
        let parsed: serde_json::Value = serde_yaml::from_str(&insertion).unwrap();
        assert_eq!(parsed["zeta"]["word"], "yes");
        assert_eq!(parsed["zeta"]["number"], "0123");
        assert_eq!(parsed["alpha"][0], "Café");
    }
}
