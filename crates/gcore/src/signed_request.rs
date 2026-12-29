//! Wire proof shared by signed daemon requests and their verifier.

use openssl::error::ErrorStack;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sha::sha256;
use openssl::sign::Signer;

use crate::json::{COMPACT, Json, dumps};

const LABEL: &str = "gobby-managed-signed-request-v1";
pub const PAYLOAD_HEADER: &str = "x-gobby-signed-payload";
pub const NONCE_HEADER: &str = "x-gobby-signed-nonce";
pub const MAC_HEADER: &str = "x-gobby-signed-mac";

/// Every field a relay could change.
pub struct MacFields<'a> {
    pub operation: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    /// The raw query string.
    pub query: &'a str,
    pub body: &'a [u8],
    pub nonce: &'a str,
    pub payload: &'a str,
}

/// Python's `derive_signed_request_key`. A digest, because the public challenge answers
/// HMAC(signature, nonce) for any nonce a caller picks.
pub fn request_key(signature: &[u8]) -> [u8; 32] {
    sha256(&[LABEL.as_bytes(), signature].concat())
}

/// Python's `signed_request_mac`, as lowercase hex.
pub fn request_mac(key: &[u8], fields: &MacFields<'_>) -> Result<String, ErrorStack> {
    let mut query: Vec<(String, String)> = form_urlencoded::parse(fields.query.as_bytes())
        .into_owned()
        .collect();
    query.sort();
    let text = |value: &str| Json::Str(value.to_owned());
    let message = dumps(
        &Json::Array(vec![
            text(LABEL),
            text(fields.operation),
            text(fields.method),
            text(fields.path),
            Json::Array(
                query
                    .iter()
                    .map(|(name, value)| Json::Array(vec![text(name), text(value)]))
                    .collect(),
            ),
            text(&hex(&sha256(fields.body))),
            text(fields.nonce),
            text(fields.payload),
        ]),
        COMPACT,
    )
    .expect("an array of strings always encodes");
    let key = PKey::hmac(key)?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
    signer.update(message.as_bytes())?;
    Ok(hex(&signer.sign_to_vec()?))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
