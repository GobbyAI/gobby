//! Send-time signed headers: a family file declares them, the self-replay computes them.
//!
//! A family policy file's `signed_headers` block declares, per block, the route it signs, the
//! header it sets, the signature kind (`hmac_sha256`, `ed25519` or `static_token`), what is
//! signed (a template over `{timestamp}` and `{body}`, the exact wire bytes) and the header value
//! template over `{signature}` with its encoding. The Python sender computes the same headers;
//! the shared vectors in `tests/contracts/signed_header_vectors.json` pin both with fixed test
//! keys derived from a label.

use std::collections::BTreeMap;

use serde_json::Value;

/// One signer's key: the half the replay signs with and the half the daemon is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SignerKey {
    pub(super) signing: Vec<u8>,
    pub(super) daemon_value: String,
}

/// The fixed test key of a shared vector, derived from its label.
pub(super) fn vector_key(_kind: &str, _label: &str) -> SignerKey {
    SignerKey {
        signing: Vec::new(),
        daemon_value: String::new(),
    }
}

/// The headers one declaration sets on a request whose wire body is `body`.
pub(super) fn signed_headers(
    _declaration: &Value,
    _key: &SignerKey,
    _body: &[u8],
    _timestamp: u64,
) -> BTreeMap<String, String> {
    BTreeMap::new()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::Value;
    use sha2::{Digest, Sha256};

    use super::{signed_headers, vector_key};

    /// An expected header value that stands for the vector's `daemon_value`.
    const DAEMON_VALUE: &str = "@daemon_value@";

    fn vectors() -> Value {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/contracts/signed_header_vectors.json");
        serde_json::from_slice(&std::fs::read(path).expect("read the shared vectors"))
            .expect("the shared vectors are JSON")
    }

    fn each_vector(document: &Value) -> &[Value] {
        document["vectors"].as_array().expect("a vector list")
    }

    fn text<'a>(vector: &'a Value, field: &str) -> &'a str {
        vector[field].as_str().expect("a text field")
    }

    /// The fixed key's material, derived here: the SHA-256 digest of the prefix and the label.
    fn material(document: &Value, label: &str) -> Vec<u8> {
        let mut digest = Sha256::new();
        digest.update(text(document, "key_prefix").as_bytes());
        digest.update(label.as_bytes());
        digest.finalize().to_vec()
    }

    fn lower_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// The daemon's half of a vector's key. A symmetric key is given to the daemon as itself, so
    /// its vector writes no key and the half is derived here; an ed25519 vector writes its public
    /// key.
    fn daemon_value(document: &Value, vector: &Value) -> String {
        match text(&vector["declaration"], "kind") {
            "ed25519" => text(vector, "daemon_value").to_owned(),
            _ => lower_hex(&material(document, text(vector, "label"))),
        }
    }

    #[test]
    fn each_shared_vector_produces_its_headers() {
        let document = vectors();
        let mut differing = Vec::new();
        for vector in each_vector(&document) {
            let declaration = &vector["declaration"];
            let key = vector_key(text(declaration, "kind"), text(vector, "label"));
            let written: BTreeMap<String, String> =
                serde_json::from_value(vector["headers"].clone()).expect("expected headers");
            let expected: BTreeMap<String, String> = written
                .into_iter()
                .map(|(name, value)| match value.as_str() {
                    DAEMON_VALUE => (name, daemon_value(&document, vector)),
                    _ => (name, value),
                })
                .collect();

            let headers = signed_headers(
                declaration,
                &key,
                text(vector, "body").as_bytes(),
                vector["timestamp"].as_u64().expect("a timestamp"),
            );

            if headers != expected {
                differing.push(format!("{}: {headers:?}", text(vector, "name")));
            }
        }

        assert!(
            differing.is_empty(),
            "vectors produced other headers: {differing:?}"
        );
    }

    #[test]
    fn each_vector_key_derives_from_its_label_and_gives_the_daemon_its_half() {
        let document = vectors();
        let mut differing = Vec::new();
        for vector in each_vector(&document) {
            let kind = text(&vector["declaration"], "kind");
            let raw = material(&document, text(vector, "label"));
            let signing = match kind {
                "ed25519" => raw,
                _ => lower_hex(&raw).into_bytes(),
            };

            let key = vector_key(kind, text(vector, "label"));

            if key.signing != signing || key.daemon_value != daemon_value(&document, vector) {
                differing.push(format!(
                    "{}: {} signing bytes, daemon value {:?}",
                    text(vector, "name"),
                    key.signing.len(),
                    key.daemon_value
                ));
            }
        }

        assert!(
            differing.is_empty(),
            "vector keys differ from their labels: {differing:?}"
        );
    }
}
