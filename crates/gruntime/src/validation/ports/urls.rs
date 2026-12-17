//! `gobby.config.url_validation.validate_endpoint_url` and the validators that call
//! it, with the parts of CPython's `urllib.parse.urlsplit` it reads.

use std::net::{Ipv4Addr, Ipv6Addr};

use icu_normalizer::ComposingNormalizerBorrowed;

use super::{Port, map_text};
use crate::json::Json;
use crate::pystr::{isspace, repr, strip};

pub(super) fn lookup(name: &str) -> Option<Port> {
    let port: Port = match name {
        // `DecisionsConfig` inherits V11; the carrier names the bound classmethod by
        // its owner.
        "gobby.config.ai.GenerationEndpointConfig.validate_api_base"
        | "gobby.config.ai.DecisionEndpointConfig.validate_api_base"
        | "gobby.config.ai.DecisionsConfig.validate_api_base"
        | "gobby.config.persistence.EmbeddingsConfig.validate_api_base" => api_base,
        "gobby.config.extensions.WebhookEndpointConfig.validate_url"
        | "gobby.config.persistence.QdrantConfig.validate_url"
        | "gobby.config.voice.OpenAICompatibleAudioBindingConfig.validate_url" => url,
        "gobby.config.skills.HubConfig.validate_base_url" => base_url,
        "gobby.config.communications.CommunicationsConfig.validate_webhook_base_url" => {
            webhook_base_url
        }
        _ => return None,
    };
    Some(port)
}

// The optional validators (`validate_optional_endpoint_url`) pass `None` through,
// which `map_text` does.
fn api_base(value: &Json) -> Result<Json, String> {
    map_text(value, |text| validate_endpoint_url(text, "api_base"))
}

fn url(value: &Json) -> Result<Json, String> {
    map_text(value, |text| validate_endpoint_url(text, "url"))
}

fn base_url(value: &Json) -> Result<Json, String> {
    map_text(value, |text| validate_endpoint_url(text, "base_url"))
}

/// An empty webhook base URL means unset.
fn webhook_base_url(value: &Json) -> Result<Json, String> {
    map_text(value, |text| {
        if text.is_empty() {
            Ok(String::new())
        } else {
            validate_endpoint_url(text, "webhook_base_url")
        }
    })
}

/// `validate_endpoint_url(value, field_name=field)` with the http/https schemes.
pub fn validate_endpoint_url(value: &str, field: &str) -> Result<String, String> {
    let normalized = strip(value);
    if normalized.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    let (scheme, netloc) = urlsplit(normalized)?;
    if scheme != "http" && scheme != "https" {
        return Err(format!("{field} must use http/https"));
    }
    let (hostname, port) = hostinfo(&netloc);
    if hostname.is_empty() || netloc.chars().any(isspace) {
        return Err(format!("{field} must include a valid host"));
    }
    if netloc.contains('@') {
        return Err(format!(
            "{field} must not embed credentials; use api_key or $secret:NAME"
        ));
    }
    if let Some(port) = port
        && !valid_port(port)
    {
        return Err(format!("{field} has an invalid port"));
    }
    Ok(normalized.to_string())
}

/// `SplitResult.port` does not raise: ASCII digits within 0 to 65535, and no more of them
/// than Python's `int` reads, leading zeros included.
fn valid_port(port: &str) -> bool {
    let digits = port.trim_start_matches('0');
    port.len() <= 4300
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && (digits.is_empty() || digits.parse::<u32>().is_ok_and(|number| number <= 65535))
}

/// `urlsplit(url)`'s scheme (lowercased) and netloc, raising its `ValueError`s.
fn urlsplit(url: &str) -> Result<(String, String), String> {
    let url: String = url
        .trim_start_matches(|character| character <= ' ')
        .chars()
        .filter(|character| !matches!(character, '\t' | '\r' | '\n'))
        .collect();
    let mut scheme = String::new();
    let mut rest = url.as_str();
    if let Some(colon) = url.find(':')
        && colon > 0
        && url.starts_with(|character: char| character.is_ascii_alphabetic())
        && url[..colon]
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "+-.".contains(character))
    {
        scheme = url[..colon].to_ascii_lowercase();
        rest = &url[colon + 1..];
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..end];
        if netloc.contains('[') != netloc.contains(']') {
            return Err("Invalid IPv6 URL".to_string());
        }
        if netloc.contains('[') {
            check_bracketed_netloc(netloc)?;
        }
    }
    check_netloc(netloc)?;
    Ok((scheme, netloc.to_string()))
}

/// `SplitResult._hostinfo`: the host and the port text (`None` when empty).
fn hostinfo(netloc: &str) -> (&str, Option<&str>) {
    let host_and_port = netloc.rsplit_once('@').map_or(netloc, |(_, after)| after);
    let (hostname, port) = match host_and_port.split_once('[') {
        Some((_, bracketed)) => {
            let (hostname, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            (hostname, after.split_once(':').map_or("", |(_, port)| port))
        }
        None => host_and_port.split_once(':').unwrap_or((host_and_port, "")),
    };
    (hostname, (!port.is_empty()).then_some(port))
}

/// `urllib.parse._check_bracketed_netloc`.
fn check_bracketed_netloc(netloc: &str) -> Result<(), String> {
    let host_and_port = netloc.rsplit_once('@').map_or(netloc, |(_, after)| after);
    let hostname = match host_and_port.split_once('[') {
        Some((before, bracketed)) => {
            if !before.is_empty() {
                return Err("Invalid IPv6 URL".to_string());
            }
            let (hostname, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !port.is_empty() && !port.starts_with(':') {
                return Err("Invalid IPv6 URL".to_string());
            }
            hostname
        }
        None => host_and_port
            .split_once(':')
            .map_or(host_and_port, |(host, _)| host),
    };
    check_bracketed_host(hostname)
}

/// `urllib.parse._check_bracketed_host`: an IPvFuture literal or an IPv6 address.
fn check_bracketed_host(hostname: &str) -> Result<(), String> {
    if let Some(future) = hostname.strip_prefix('v') {
        // `\Av[a-fA-F0-9]+\..+\z`
        let valid = future.split_once('.').is_some_and(|(version, address)| {
            !version.is_empty()
                && version.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !address.is_empty()
                && !address.contains('\n')
        });
        return if valid {
            Ok(())
        } else {
            Err("IPvFuture address is invalid".to_string())
        };
    }
    if hostname.parse::<Ipv4Addr>().is_ok() {
        return Err("An IPv4 address cannot be in brackets".to_string());
    }
    // `ipaddress.IPv6Address` takes a non-empty `%` scope id without another `%`.
    let address = match hostname.split_once('%') {
        Some((address, zone)) if !zone.is_empty() && !zone.contains('%') => address,
        Some(_) => "",
        None => hostname,
    };
    if address.parse::<Ipv6Addr>().is_ok() {
        Ok(())
    } else {
        Err(format!(
            "{} does not appear to be an IPv4 or IPv6 address",
            repr(hostname)
        ))
    }
}

/// `urllib.parse._checknetloc`: characters that NFKC turns into URL delimiters.
fn check_netloc(netloc: &str) -> Result<(), String> {
    if netloc.is_ascii() {
        return Ok(());
    }
    let stripped: String = netloc
        .chars()
        .filter(|character| !matches!(character, '@' | ':' | '#' | '?'))
        .collect();
    let normalized = ComposingNormalizerBorrowed::new_nfkc().normalize(&stripped);
    if normalized == stripped || !normalized.contains(['/', '?', '#', '@', ':']) {
        return Ok(());
    }
    Err(format!(
        "netloc '{netloc}' contains invalid characters under NFKC normalization"
    ))
}
