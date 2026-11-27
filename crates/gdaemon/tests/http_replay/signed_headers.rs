//! Send-time signed headers: a family file declares them, the self-replay computes them.
//!
//! A family policy file's `signed_headers` block declares, per block, the route it signs, the
//! header it sets, the signature kind (`hmac_sha256`, `ed25519` or `static_token`), what is
//! signed (a template over `{timestamp}` and `{body}`, the exact wire bytes) and the header value
//! template over `{signature}` with its encoding. The Python sender computes the same headers;
//! the shared vectors in `tests/contracts/signed_header_vectors.json` pin both with fixed test
//! keys derived from a label.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The shared vectors' fixed keys are the SHA-256 digest of this prefix and the vector's label.
const VECTOR_KEY_PREFIX: &str = "pilot signed header vector key:";

/// One signer's key: the half the replay signs with and the half the daemon is given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SignerKey {
    pub(super) signing: Vec<u8>,
    pub(super) daemon_value: String,
}

fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn ed25519_pair(seed: &[u8]) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(seed).expect("an ed25519 seed is 32 bytes")
}

/// The fixed test key of a shared vector, derived from its label.
///
/// An ed25519 key uses the digest as its seed and gives the daemon the raw public key in hex;
/// any other kind's key is the digest's hex text, which the daemon is given as itself.
pub(super) fn vector_key(kind: &str, label: &str) -> SignerKey {
    let mut digest = Sha256::new();
    digest.update(VECTOR_KEY_PREFIX.as_bytes());
    digest.update(label.as_bytes());
    let material = digest.finalize().to_vec();
    if kind == "ed25519" {
        let daemon_value = lower_hex(ed25519_pair(&material).public_key().as_ref());
        return SignerKey {
            signing: material,
            daemon_value,
        };
    }
    let text = lower_hex(&material);
    SignerKey {
        signing: text.clone().into_bytes(),
        daemon_value: text,
    }
}

fn field<'a>(declaration: &'a Value, name: &str) -> &'a str {
    declaration[name]
        .as_str()
        .unwrap_or_else(|| panic!("a signed header declaration gives {name} as text"))
}

/// `template` with each `{timestamp}` and `{body}` substituted in one pass, so a brace inside
/// the body is never read as a placeholder.
fn message(template: &str, body: &[u8], timestamp: u64) -> Vec<u8> {
    let stamp = timestamp.to_string();
    let mut out = Vec::new();
    let mut rest = template;
    loop {
        let next = [("{timestamp}", stamp.as_bytes()), ("{body}", body)]
            .into_iter()
            .filter_map(|(placeholder, value)| {
                rest.find(placeholder)
                    .map(|at| (at, placeholder.len(), value))
            })
            .min_by_key(|(at, _, _)| *at);
        let Some((at, length, value)) = next else {
            out.extend_from_slice(rest.as_bytes());
            return out;
        };
        out.extend_from_slice(&rest.as_bytes()[..at]);
        out.extend_from_slice(value);
        rest = &rest[at + length..];
    }
}

/// The headers one declaration sets on a request whose wire body is `body`.
pub(super) fn signed_headers(
    declaration: &Value,
    key: &SignerKey,
    body: &[u8],
    timestamp: u64,
) -> BTreeMap<String, String> {
    let header = field(declaration, "header").to_owned();
    let kind = field(declaration, "kind");
    if kind == "static_token" {
        let token = String::from_utf8(key.signing.clone()).expect("a static token is text");
        return BTreeMap::from([(header, token)]);
    }
    let signed = message(field(declaration, "signs"), body, timestamp);
    let raw = match kind {
        "hmac_sha256" => {
            let mut mac = Hmac::<Sha256>::new_from_slice(&key.signing).expect("an hmac key");
            mac.update(&signed);
            mac.finalize().into_bytes().to_vec()
        }
        "ed25519" => ed25519_pair(&key.signing).sign(&signed).as_ref().to_vec(),
        other => panic!("unknown signing kind {other:?}"),
    };
    let encoded = match field(declaration, "encoding") {
        "hex" => lower_hex(&raw),
        "base64" => STANDARD.encode(&raw),
        other => panic!("unknown signature encoding {other:?}"),
    };
    let mut headers = BTreeMap::from([(
        header,
        field(declaration, "value").replace("{signature}", &encoded),
    )]);
    if let Some(stamp) = declaration["timestamp_header"].as_str() {
        headers.insert(stamp.to_owned(), timestamp.to_string());
    }
    headers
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
