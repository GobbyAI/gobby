//! Teams webhook verification, a port of `TeamsAdapter.verify_webhook`
//! (`src/gobby/communications/adapters/teams.py`) with the key handling of PyJWT's
//! `PyJWKClient`. Only the dormant webhook route calls it, and the key fetch is left to the
//! caller.
//!
//! It is stricter than Python on requests the Bot Framework does not send: a token must
//! expire, its times must be numbers, its key must have at least 2048 bits, a critical
//! header is refused, and so is a second `Authorization` header. A failed search for an
//! unknown key also starts the cooldown, which in PyJWT only a successful fetch does.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde_json::{Map, Value};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::adapter::AdapterCall;

/// Where the Bot Framework publishes its signing keys.
pub const TEAMS_KEYS_URL: &str = "https://login.botframework.com/v1/.well-known/keys";

/// How long one fetch of the key set may take.
pub const TEAMS_KEYS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a fetched key set is used.
pub const TEAMS_KEYS_LIFETIME: Duration = Duration::from_secs(300);

/// How long after a fetch an unknown key ID cannot cause another.
pub const TEAMS_KEYS_COOLDOWN: Duration = Duration::from_secs(30);

const ISSUER: &str = "https://api.botframework.com";

/// Base64url with or without its padding, as PyJWT reads it.
const BASE64URL: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Fetches the JSON key set at [`TEAMS_KEYS_URL`].
pub trait TeamsKeySource: Send + Sync {
    fn fetch(&self) -> AdapterCall<'_, Value>;
}

/// Verifies the webhooks of one Teams channel.
pub struct TeamsWebhookVerifier {
    app_id: String,
    source: Arc<dyn TeamsKeySource>,
    /// Held during a fetch, so webhooks that need the same keys share it.
    keys: Mutex<Option<KeySet>>,
}

type SigningKey = RsaPublicKeyComponents<Vec<u8>>;

struct KeySet {
    by_id: HashMap<String, SigningKey>,
    fetched: Instant,
    /// When the cooldown for unknown key IDs last started: at this set's fetch, or at a
    /// later search that failed, so that such IDs cannot queue a fetch each in an outage.
    searched: Instant,
}

/// A token whose claims hold, but whose signature is not checked yet.
struct Token<'a> {
    key_id: String,
    signed: &'a str,
    signature: Vec<u8>,
}

impl TeamsWebhookVerifier {
    /// A verifier for the bot `app_id`, which fetches no keys until a webhook needs one.
    pub fn new(app_id: &str, source: Arc<dyn TeamsKeySource>) -> Self {
        Self {
            app_id: app_id.to_owned(),
            source,
            keys: Mutex::new(None),
        }
    }

    /// Whether the request carries a token that the Bot Framework signed for this bot.
    ///
    /// The signature covers the token, not the payload: only the payload's `serviceUrl` is
    /// tied to it, by having to equal the token's. The signature is checked after the rest, so
    /// that a request refused anyway fetches no keys. The keys can take a while to arrive, so
    /// the token's times must still hold once they have.
    pub async fn verify(
        &self,
        payload: &[u8],
        headers: &[(String, String)],
        now: SystemTime,
    ) -> bool {
        let began = Instant::now();
        let Some(token) = read_token(payload, headers, &self.app_id, now) else {
            return false;
        };
        let mut keys = self.keys.lock().await;
        if keys
            .as_ref()
            .is_none_or(|set| set.fetched.elapsed() > TEAMS_KEYS_LIFETIME)
        {
            *keys = None;
            *keys = self.fetch().await;
        }
        if let Some(set) = keys.as_mut().filter(|set| {
            !set.by_id.contains_key(&token.key_id) && set.searched.elapsed() >= TEAMS_KEYS_COOLDOWN
        }) {
            set.searched = Instant::now();
            if let Some(found) = self.fetch().await {
                *set = found;
            }
        }
        let signed = keys
            .as_ref()
            .and_then(|set| set.by_id.get(&token.key_id))
            .is_some_and(|key| {
                key.verify(
                    &RSA_PKCS1_2048_8192_SHA256,
                    token.signed.as_bytes(),
                    &token.signature,
                )
                .is_ok()
            });
        signed
            && now
                .checked_add(began.elapsed())
                .is_some_and(|later| read_token(payload, headers, &self.app_id, later).is_some())
    }

    async fn fetch(&self) -> Option<KeySet> {
        let set = tokio::time::timeout(TEAMS_KEYS_TIMEOUT, self.source.fetch())
            .await
            .ok()?
            .ok()?;
        let mut by_id = HashMap::new();
        for (id, key) in set.get("keys")?.as_array()?.iter().filter_map(signing_key) {
            // The first key with an ID wins, as in Python.
            by_id.entry(id).or_insert(key);
        }
        let now = Instant::now();
        (!by_id.is_empty()).then_some(KeySet {
            by_id,
            fetched: now,
            searched: now,
        })
    }
}

/// An RSA signing key and its ID, from one member of the key set.
fn signing_key(key: &Value) -> Option<(String, SigningKey)> {
    let field = |name| key.get(name).and_then(Value::as_str);
    let signs = key
        .get("use")
        .is_none_or(|used| used.is_null() || used == "sig");
    if field("kty") != Some("RSA") || !signs {
        return None;
    }
    let number = |name| BASE64URL.decode(field(name)?).ok();
    let id = field("kid").filter(|id| !id.is_empty())?;
    let key = SigningKey {
        n: number("n")?,
        e: number("e")?,
    };
    Some((id.to_owned(), key))
}

/// The request's token, unless something other than its signature refuses it.
fn read_token<'a>(
    payload: &[u8],
    headers: &'a [(String, String)],
    app_id: &str,
    now: SystemTime,
) -> Option<Token<'a>> {
    let mut sent = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"));
    let (Some((_, authorization)), None) = (sent.next(), sent.next()) else {
        return None;
    };
    let (scheme, token) = authorization.split_at_checked(7)?;
    if !scheme.eq_ignore_ascii_case("bearer ") {
        return None;
    }
    let (signed, signature) = token.rsplit_once('.')?;
    let (header, claims) = signed.split_once('.')?;
    let (header, claims) = (object(header)?, object(claims)?);
    if header.get("alg")? != "RS256"
        || header.contains_key("crit")
        || header.get("b64") == Some(&Value::Bool(false))
        || !claims_hold(&claims, app_id, now)?
    {
        return None;
    }
    let service = claims.get("serviceUrl")?.as_str()?;
    let activity: Value = serde_json::from_slice(payload).ok()?;
    if !service.starts_with("https://") || activity.get("serviceUrl")? != service {
        return None;
    }
    Some(Token {
        key_id: header.get("kid")?.as_str()?.to_owned(),
        signed,
        signature: BASE64URL.decode(signature).ok()?,
    })
}

fn object(part: &str) -> Option<Map<String, Value>> {
    serde_json::from_slice(&BASE64URL.decode(part).ok()?).ok()
}

/// Whether the token is from the Bot Framework, for this bot and valid now.
fn claims_hold(claims: &Map<String, Value>, app_id: &str, now: SystemTime) -> Option<bool> {
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
    // Python drops the fraction of a claimed time, but not of the current one.
    let begun = |name| {
        claims
            .get(name)
            .is_none_or(|time| time.as_f64().is_some_and(|time| time.trunc() <= now))
    };
    let text = |name| claims.get(name).is_none_or(Value::is_string);
    let audience = match claims.get("aud")? {
        Value::String(audience) => audience == app_id,
        Value::Array(audiences) => {
            audiences.iter().all(Value::is_string)
                && audiences.iter().any(|audience| audience == app_id)
        }
        _ => false,
    };
    Some(
        !app_id.is_empty()
            && audience
            && claims.get("iss")? == ISSUER
            && claims.get("exp")?.as_f64()?.trunc() > now
            && begun("nbf")
            && begun("iat")
            && text("sub")
            && text("jti"),
    )
}
