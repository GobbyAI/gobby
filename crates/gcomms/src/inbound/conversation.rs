#[cfg(test)]
fn conversation_key(_metadata: &serde_json::Value) -> Result<Option<String>, &'static str> {
    Err("inbound conversation routing unavailable")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::conversation_key;

    #[test]
    fn conversation_keys_match_the_python_oracle() {
        for (metadata, expected) in [
            (json!({"conversation_type": "private"}), None),
            (json!({"conversation_type": "private", "chat_id": 42}), None),
            (
                json!({"conversation_type": "group", "chat_id": -42}),
                Some("group:-42"),
            ),
            (
                json!({"conversation_type": "supergroup", "chat_id": " -42 ", "message_thread_id": 7}),
                Some("topic:-42:7"),
            ),
        ] {
            assert_eq!(
                conversation_key(&metadata)
                    .expect("normalize conversation key")
                    .as_deref(),
                expected
            );
        }
        for (metadata, expected) in [
            (
                json!({"conversation_type": "group"}),
                "Scoped communications message is missing chat_id",
            ),
            (
                json!({"conversation_type": "group", "chat_id": true}),
                "Scoped communications message is missing chat_id",
            ),
            (
                json!({"conversation_type": "group", "chat_id": "-42", "message_thread_id": []}),
                "Topic communications message has invalid message_thread_id",
            ),
        ] {
            assert_eq!(conversation_key(&metadata), Err(expected));
        }
    }
}
