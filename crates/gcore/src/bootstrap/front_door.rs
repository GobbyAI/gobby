//! The `front_door` bootstrap block, parsed identically by
//! `src/gobby/config/bootstrap.py`.
//!
//! A loopback `bind_host` takes any block. A non-loopback one needs the front
//! door enabled (a disabled front door binds Python on the public ports, so a
//! TLS block would secure nothing) and `tls.mode` set to `self-signed` or
//! `files` (the front door serves plaintext only to loopback peers).

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv6Addr};

use super::run_mode::python_strip;

const FRONT_DOOR_KEYS: [&str; 3] = ["enabled", "routes", "tls"];

const TLS_KEYS: [&str; 4] = ["mode", "cert", "key", "sans"];

/// Certificate path used by `self-signed` and `files` modes unless `tls.cert` is set.
pub const DEFAULT_FRONT_DOOR_CERT: &str = "~/.gobby/tls/front_door.crt";

/// Private key path used by `self-signed` and `files` modes unless `tls.key` is set.
pub const DEFAULT_FRONT_DOOR_KEY: &str = "~/.gobby/tls/front_door.key";

/// How the front door serves one route family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteBackend {
    Proxy,
    Native,
    Compare,
}

impl RouteBackend {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "proxy" => Some(Self::Proxy),
            "native" => Some(Self::Native),
            "compare" => Some(Self::Compare),
            _ => None,
        }
    }
}

/// Where the front door's certificate comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TlsMode {
    /// Plaintext; only permitted on a loopback `bind_host`.
    #[default]
    Off,
    /// Generated once by gdaemon at `cert`/`key`, then reused.
    SelfSigned,
    /// An operator-supplied PEM pair at `cert`/`key`.
    Files,
}

impl TlsMode {
    fn parse(value: &serde_yaml::Value) -> Option<Self> {
        // An unquoted YAML 1.1 `off` is boolean false to PyYAML.
        if value.as_bool() == Some(false) {
            return Some(Self::Off);
        }
        match value.as_str()? {
            "off" => Some(Self::Off),
            "self-signed" => Some(Self::SelfSigned),
            "files" => Some(Self::Files),
            _ => None,
        }
    }
}

/// The `front_door.tls` block. `cert` and `key` are written as configured;
/// gdaemon expands a leading `~` when it opens them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsBootstrap {
    pub mode: TlsMode,
    pub cert: String,
    pub key: String,
    /// Extra DNS names or IP literals for a generated certificate.
    pub sans: Vec<String>,
}

impl Default for TlsBootstrap {
    fn default() -> Self {
        Self {
            mode: TlsMode::Off,
            cert: DEFAULT_FRONT_DOOR_CERT.to_owned(),
            key: DEFAULT_FRONT_DOOR_KEY.to_owned(),
            sans: Vec::new(),
        }
    }
}

/// The `front_door` bootstrap block. Families absent from `routes` take their
/// family's default (`RouteFamily::default_backend`).
/// Unknown family names are accepted because Stage 2 leaves introduce families.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontDoorBootstrap {
    pub enabled: bool,
    pub routes: BTreeMap<String, RouteBackend>,
    pub tls: TlsBootstrap,
}

impl Default for FrontDoorBootstrap {
    fn default() -> Self {
        Self {
            enabled: true,
            routes: BTreeMap::new(),
            tls: TlsBootstrap::default(),
        }
    }
}

/// Python's `is_loopback_host` (`src/gobby/config/bootstrap.py:311-313`): `localhost`, or a
/// loopback IP literal, with either bracket dropped by itself. An IPv4-mapped loopback
/// address counts, as it does in Python 3.13 and later.
pub fn is_loopback_host(host: &str) -> bool {
    loopback_host(host).is_some()
}

/// The `localhost` or loopback IP literal that `host` spells, as Python's `_loopback_host`
/// (`src/gobby/config/bootstrap.py:299-308`) returns it.
fn loopback_host(host: &str) -> Option<&str> {
    let stripped = python_strip(host);
    if stripped.eq_ignore_ascii_case("localhost") {
        return Some(stripped);
    }
    let bare = stripped.strip_prefix('[').unwrap_or(stripped);
    let bare = bare.strip_suffix(']').unwrap_or(bare);
    is_loopback_address(bare).then_some(bare)
}

/// The text a `bind_host` is stored as: a loopback host as it was classified, because a
/// resolver could answer the raw spelling with another address, and any other host as written.
pub(super) fn stored_bind_host(host: &str) -> String {
    loopback_host(host).unwrap_or(host).to_owned()
}

/// Python's `ipaddress.ip_address(text).is_loopback`, where text that is no address is not.
///
/// An IPv6 address may carry a `%` scope suffix, accepted as Python's
/// `IPv6Address._split_scope_id` accepts it: split at the first `%`, with a non-empty
/// scope holding no further `%`. Python refuses a `/` anywhere in the text, so a scope
/// holds none either, and is otherwise unchecked. An IPv4 address takes no scope.
pub fn is_loopback_address(text: &str) -> bool {
    if let Some((address, scope)) = text.split_once('%') {
        if scope.is_empty() || scope.contains(['%', '/']) {
            return false;
        }
        return address.parse::<Ipv6Addr>().is_ok_and(is_loopback_v6);
    }
    match text.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => address.is_loopback(),
        Ok(IpAddr::V6(address)) => is_loopback_v6(address),
        Err(_) => false,
    }
}

fn is_loopback_v6(address: Ipv6Addr) -> bool {
    address.is_loopback() || address.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
}

/// Parse a boolean the same way `src/gobby/config/bootstrap.py` does. PyYAML
/// resolves plain YAML 1.1 words such as `yes` to bool while serde_yaml keeps
/// them as strings, so both parsers accept a bool or one of these words.
pub(super) fn yaml_bool(value: &serde_yaml::Value) -> Option<bool> {
    if let Some(flag) = value.as_bool() {
        return Some(flag);
    }
    match python_strip(value.as_str()?).to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub(super) fn parse_front_door(
    value: Option<&serde_yaml::Value>,
    bind_host: &str,
) -> anyhow::Result<FrontDoorBootstrap> {
    let front_door = parse_front_door_block(value)?;
    if is_loopback_host(bind_host) {
        return Ok(front_door);
    }
    if !front_door.enabled {
        anyhow::bail!(
            "front_door.enabled: false requires a loopback bind_host (got '{bind_host}'); \
             set bind_host to a loopback address, or enable the front door"
        );
    }
    if front_door.tls.mode == TlsMode::Off {
        anyhow::bail!(
            "front_door.tls.mode must be self-signed or files when bind_host '{bind_host}' \
             is not loopback"
        );
    }
    Ok(front_door)
}

fn parse_front_door_block(value: Option<&serde_yaml::Value>) -> anyhow::Result<FrontDoorBootstrap> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(FrontDoorBootstrap::default());
    };
    let Some(map) = value.as_mapping() else {
        anyhow::bail!("bootstrap.yaml field `front_door` must be a mapping");
    };
    reject_unknown_keys(map, &FRONT_DOOR_KEYS, "front_door")?;
    let enabled = match value.get("enabled") {
        None => true,
        Some(v) => {
            yaml_bool(v).ok_or_else(|| anyhow::anyhow!("front_door.enabled must be a boolean"))?
        }
    };
    let mut routes = BTreeMap::new();
    match value.get("routes") {
        None | Some(serde_yaml::Value::Null) => {}
        Some(serde_yaml::Value::Mapping(entries)) => {
            for (family, backend) in entries {
                let family = family.as_str().filter(|f| !f.is_empty()).ok_or_else(|| {
                    anyhow::anyhow!("front_door.routes keys must be non-empty strings")
                })?;
                let backend = backend
                    .as_str()
                    .and_then(RouteBackend::parse)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "front_door.routes.{family} must be one of: proxy, native, compare"
                        )
                    })?;
                routes.insert(family.to_owned(), backend);
            }
        }
        Some(_) => anyhow::bail!("front_door.routes must be a mapping"),
    }
    Ok(FrontDoorBootstrap {
        enabled,
        routes,
        tls: parse_tls(value.get("tls"))?,
    })
}

fn parse_tls(value: Option<&serde_yaml::Value>) -> anyhow::Result<TlsBootstrap> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(TlsBootstrap::default());
    };
    let Some(map) = value.as_mapping() else {
        anyhow::bail!("front_door.tls must be a mapping");
    };
    reject_unknown_keys(map, &TLS_KEYS, "front_door.tls")?;
    let mode = match value.get("mode") {
        None => TlsMode::Off,
        Some(v) => TlsMode::parse(v).ok_or_else(|| {
            anyhow::anyhow!("front_door.tls.mode must be one of: off, self-signed, files")
        })?,
    };
    Ok(TlsBootstrap {
        mode,
        cert: tls_path(value, "cert", DEFAULT_FRONT_DOOR_CERT)?,
        key: tls_path(value, "key", DEFAULT_FRONT_DOOR_KEY)?,
        sans: parse_sans(value.get("sans"))?,
    })
}

fn tls_path(tls: &serde_yaml::Value, field: &str, default: &str) -> anyhow::Result<String> {
    match tls.get(field) {
        None => Ok(default.to_owned()),
        Some(v) => v
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("front_door.tls.{field} must be a string")),
    }
}

fn parse_sans(value: Option<&serde_yaml::Value>) -> anyhow::Result<Vec<String>> {
    let entries = match value {
        None | Some(serde_yaml::Value::Null) => return Ok(Vec::new()),
        Some(serde_yaml::Value::Sequence(entries)) => entries,
        Some(_) => {
            anyhow::bail!("front_door.tls.sans must be a list of DNS names or IP literals")
        }
    };
    entries
        .iter()
        .map(|entry| {
            let name = entry
                .as_str()
                .map(python_strip)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!("front_door.tls.sans entries must be non-empty strings")
                })?;
            if name.parse::<IpAddr>().is_ok_and(|ip| ip.is_unspecified()) {
                anyhow::bail!("front_door.tls.sans cannot name the unspecified address {name}");
            }
            Ok(name.to_owned())
        })
        .collect()
}

fn reject_unknown_keys(
    map: &serde_yaml::Mapping,
    allowed: &[&str],
    block: &str,
) -> anyhow::Result<()> {
    let mut unknown: Vec<String> = map
        .keys()
        .filter(|key| !key.as_str().is_some_and(|k| allowed.contains(&k)))
        .map(|key| {
            key.as_str()
                .map_or_else(|| format!("{key:?}"), str::to_owned)
        })
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort();
    anyhow::bail!(
        "{block} has unknown keys: {} (allowed: {})",
        unknown.join(", "),
        allowed.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::{TlsMode, is_loopback_host};
    use crate::bootstrap::parse_hub_database_bootstrap;

    /// Every answer is Python 3.14.3's `is_loopback_host` (`src/gobby/config/bootstrap.py:299-313`)
    /// for the same text: either bracket is dropped by itself, then `ipaddress.ip_address` reads
    /// the rest, with an IPv6 scope that is not empty and holds no `%` and no `/`.
    #[test]
    fn is_loopback_host_reads_scopes_brackets_and_mapped_addresses_as_python_does() {
        let cases = [
            // A scoped IPv6 loopback.
            ("::1%x", true),
            ("::1%25x", true),
            ("::1%lo0", true),
            ("::1%1", true),
            ("::1% x", true),
            ("::1%\u{e9}", true),
            ("[::1%x]", true),
            ("[::1%25x]", true),
            ("[::1%[]", true),
            ("::1%x]", true),
            (" [::1%x] ", true),
            ("::ffff:127.0.0.1%x", true),
            // A malformed scope, or one on an address that takes none.
            ("::1%", false),
            ("[::1%]", false),
            ("::1%]", false),
            ("::1% ", false),
            ("::1%%", false),
            ("::1%%x", false),
            ("::1%x%y", false),
            ("::1%x/64", false),
            ("[::1]%x", false),
            ("%x", false),
            ("127.0.0.1%x", false),
            ("[127.0.0.1%x]", false),
            ("localhost%x", false),
            // A scope on an address that is not loopback.
            ("::2%x", false),
            ("fe80::1%x", false),
            ("::ffff:10.0.0.5%x", false),
            // Names, addresses and brackets with no scope.
            ("localhost", true),
            ("LocalHost", true),
            ("127.0.0.1", true),
            ("127.9.8.7", true),
            ("::1", true),
            ("0:0:0:0:0:0:0:1", true),
            ("[127.0.0.1]", true),
            ("[::1]", true),
            ("[::1", true),
            ("::1]", true),
            ("::ffff:127.0.0.1", true),
            ("::ffff:7f00:1", true),
            ("[::ffff:127.0.0.1]", true),
            ("[localhost]", false),
            ("localhost.", false),
            ("[[::1]]", false),
            ("[ ::1 ]", false),
            ("::1/128", false),
            ("127.0.0.01", false),
            ("127.1", false),
            ("127.0.0.1, 127.0.0.1", false),
            ("::ffff:10.0.0.5", false),
            ("::127.0.0.1", false),
            ("::", false),
            ("0.0.0.0", false),
            ("10.0.0.5", false),
            ("128.0.0.1", false),
            ("gobby.example", false),
            ("[]", false),
            (" ", false),
            ("", false),
        ];
        let native = cases.map(|(host, _)| (host, is_loopback_host(host)));
        assert_eq!(native, cases);
    }

    /// The characters around an address that `_loopback_host` (`src/gobby/config/bootstrap.py:301`)
    /// drops are those `str.strip` drops, as Python 3.14.3 answers for every code point. They are
    /// Unicode's `White_Space`, which `str::trim` drops, and U+001C to U+001F, which it keeps.
    #[test]
    fn is_loopback_host_strips_the_whitespace_python_str_strip_does() {
        let python: Vec<u32> = python_strips().collect();
        let native: Vec<u32> = ('\0'..=char::MAX)
            .filter(|space| is_loopback_host(&format!("{space}127.0.0.1{space}")))
            .map(u32::from)
            .collect();
        assert_eq!(native, python);
    }

    /// What a bootstrap file with this `bind_host`, written as YAML, and `front_door` block
    /// gives: the parsed `bind_host`, `front_door.enabled` and whether TLS is off, or which of
    /// the two refusals of a host that is not loopback it meets.
    fn loaded(bind_host: &str, front_door: &str) -> Result<(String, bool, bool), &'static str> {
        // Python refuses a local bootstrap that names no `files_home`.
        let contents = format!("files_home: /srv/gobby\nbind_host: {bind_host}\n{front_door}");
        match parse_hub_database_bootstrap(&contents) {
            Ok(parsed) => {
                let parsed = parsed.expect("a mapping");
                let front_door = parsed.front_door;
                let plaintext = front_door.tls.mode == TlsMode::Off;
                Ok((parsed.bind_host, front_door.enabled, plaintext))
            }
            Err(error) => {
                let error = error.to_string();
                if error.starts_with("front_door.enabled: false requires a loopback bind_host") {
                    Err("disabled")
                } else if error.starts_with("front_door.tls.mode must be self-signed or files") {
                    Err("plaintext")
                } else {
                    panic!("{bind_host} {front_door:?} -> {error}")
                }
            }
        }
    }

    /// A host that `is_loopback_host` accepts is stored as the text that was classified, with
    /// whitespace and either bracket stripped, as Python's `bootstrap_from_mapping` stores it
    /// (`src/gobby/config/bootstrap.py:244`, `:299-308`). A resolver could answer the raw text
    /// with another address. The spellings are those of
    /// `test_direct_backend_binds_the_loopback_host_it_classified`
    /// (`tests/test_runner_backend.py:76-114`). Every answer is Python 3.14.3's for the same YAML.
    #[test]
    fn loopback_bind_host_is_stored_as_it_was_classified() {
        let python = [
            (r#""[::1]""#, "::1"),
            (r#""[127.0.0.1""#, "127.0.0.1"),
            (r#""127.0.0.1]""#, "127.0.0.1"),
            (r#""\x1c127.0.0.1\x1f""#, "127.0.0.1"),
            (r#"" localhost ""#, "localhost"),
        ]
        .map(|(yaml, host)| (yaml, Ok((host.to_owned(), true, true))));
        let native = python.clone().map(|(yaml, _)| (yaml, loaded(yaml, "")));
        assert_eq!(native, python);
    }

    /// Python's `bootstrap_from_mapping` (`src/gobby/config/bootstrap.py:244`) stores a host that
    /// `is_loopback_host` refuses as the file has it. Brackets hold an address, so `[localhost]`
    /// is not loopback. This passes while every host is stored as written; stripping whitespace
    /// or brackets from a host that is not loopback turns it red.
    #[test]
    fn bind_host_that_is_not_loopback_is_stored_as_written() {
        let stored = loaded(
            r#"" [localhost] ""#,
            "front_door:\n  tls:\n    mode: self-signed\n",
        );
        assert_eq!(stored, Ok((" [localhost] ".to_owned(), true, false)));
    }

    /// Python's `_parse_front_door` (`src/gobby/config/bootstrap.py:316-332`) takes any block on
    /// a host that `is_loopback_host` accepts: the front door may serve plaintext, and it may be
    /// disabled. Every answer is Python 3.14.3's `bootstrap_from_mapping` for the same YAML.
    #[test]
    fn bind_host_takes_a_plaintext_or_disabled_front_door_where_python_reads_loopback() {
        let loopback = [
            r#""::1%lo0""#,
            r#""[::1%lo0]""#,
            r#""::ffff:127.0.0.1""#,
            r#""[::1""#,
            r#""::1]""#,
            r#""\x1c127.0.0.1\x1f""#,
            r#""\x1dlocalhost\x1e""#,
        ];
        let public = [
            r#""::1%""#,
            r#""::1%x%y""#,
            r#""fe80::1%lo0""#,
            r#""::ffff:10.0.0.5""#,
            r#""[localhost]""#,
            r#""127.0.0.1%lo0""#,
        ];
        let blocks = ["", "front_door:\n  enabled: false\n"];

        let answer = |yaml: &str, block: &str| {
            loaded(yaml, block).map(|(_bind_host, enabled, plaintext)| (enabled, plaintext))
        };
        let native: Vec<_> = loopback
            .into_iter()
            .chain(public)
            .map(|yaml| (yaml, blocks.map(|block| answer(yaml, block))))
            .collect();

        let accepted = loopback.map(|yaml| (yaml, [Ok((true, true)), Ok((false, true))]));
        let refused = public.map(|yaml| (yaml, [Err("plaintext"), Err("disabled")]));
        let python: Vec<_> = accepted.into_iter().chain(refused).collect();
        assert_eq!(native, python);
    }

    /// Python's `_parse_yaml_bool` (`src/gobby/config/bootstrap.py:281-295`) drops the characters
    /// `str.strip` drops around a quoted boolean, U+001C to U+001F with them, and refuses the
    /// value with any other character around it. Every answer is Python 3.14.3's
    /// `bootstrap_from_mapping` for the same YAML. The characters tried are all those `str::trim`
    /// drops, all control characters, and four invisible ones that neither function drops.
    #[test]
    fn quoted_boolean_strips_the_whitespace_python_str_strip_does() {
        let enabled = |space: u32, word: &str| {
            let contents = format!(
                "files_home: /srv/gobby\nbind_host: 127.0.0.1\n\
                 front_door:\n  enabled: \"\\u{space:04x}{word}\\u{space:04x}\"\n"
            );
            parse_hub_database_bootstrap(&contents)
                .map(|parsed| parsed.expect("a mapping").front_door.enabled)
                .map_err(|error| error.to_string())
        };
        let refused = ["yes", "no"].map(|_| Err("front_door.enabled must be a boolean".to_owned()));

        let native: Vec<_> = strip_candidates()
            .map(u32::from)
            .map(|space| (space, ["yes", "no"].map(|word| enabled(space, word))))
            .filter(|(_, answers)| *answers != refused)
            .collect();

        let python: Vec<_> = python_strips()
            .map(|space| (space, [Ok(true), Ok(false)]))
            .collect();
        assert_eq!(native, python);
    }

    /// Python's `_parse_tls_sans` (`src/gobby/config/bootstrap.py:392-411`) drops the characters
    /// `str.strip` drops around a name, U+001C to U+001F with them, and keeps any other. It
    /// strips first, so it refuses an entry made only of them as empty, and an unspecified
    /// address between them as unspecified. Every answer is Python 3.14.3's
    /// `bootstrap_from_mapping` for the same YAML.
    #[test]
    fn tls_name_strips_the_whitespace_python_str_strip_does() {
        let names = ["box.lan", "", "0.0.0.0"];
        let sans = |space: char, name: &str| {
            let space = u32::from(space);
            let contents = format!(
                "files_home: /srv/gobby\nbind_host: 127.0.0.1\n\
                 front_door:\n  tls:\n    sans: [\"\\u{space:04x}{name}\\u{space:04x}\"]\n"
            );
            parse_hub_database_bootstrap(&contents)
                .map(|parsed| parsed.expect("a mapping").front_door.tls.sans)
                .map_err(|error| error.to_string())
        };
        let kept = |space: char| names.map(|name| Ok(vec![format!("{space}{name}{space}")]));

        let native: Vec<_> = strip_candidates()
            .map(|space| (space, names.map(|name| sans(space, name))))
            .filter(|(space, answers)| *answers != kept(*space))
            .map(|(space, answers)| (u32::from(space), answers))
            .collect();

        let stripped = [
            Ok(vec!["box.lan".to_owned()]),
            Err("front_door.tls.sans entries must be non-empty strings".to_owned()),
            Err("front_door.tls.sans cannot name the unspecified address 0.0.0.0".to_owned()),
        ];
        let python: Vec<_> = python_strips()
            .map(|space| (space, stripped.clone()))
            .collect();
        assert_eq!(native, python);
    }

    /// All characters `str::trim` drops, all control characters, and four invisible ones that
    /// neither `str::trim` nor Python's `str.strip` drops.
    fn strip_candidates() -> impl Iterator<Item = char> {
        ('\0'..=char::MAX).filter(|space| {
            let near_miss = matches!(space, '\u{180e}' | '\u{200b}' | '\u{2060}' | '\u{feff}');
            space.is_whitespace() || space.is_control() || near_miss
        })
    }

    /// The code points Python 3.14.3's `str.strip` drops.
    fn python_strips() -> impl Iterator<Item = u32> {
        (0x09..=0x0d)
            .chain(0x1c..=0x20)
            .chain([0x85, 0xa0, 0x1680])
            .chain(0x2000..=0x200a)
            .chain([0x2028, 0x2029, 0x202f, 0x205f, 0x3000])
    }
}
