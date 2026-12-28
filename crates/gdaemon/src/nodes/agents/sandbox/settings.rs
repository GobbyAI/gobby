//! Renders resolved grants as SRT's settings schema (`srt_settings.py`), and
//! serializes them with sorted keys and no spaces, as the oracle hashes them.

use super::{
    paths::{ResolvedPaths, expand_user, resolve_nonstrict, subtree_prefix, text},
    tables::SRT_DEFAULT_WRITE_PATHS,
};
use gobby_core::json::{CANONICAL, Json, dumps};
use serde_json::{Value, json};
use std::path::Path;

/// Harmless violations SRT should not record. Enforcement is unchanged.
const IGNORED_VIOLATIONS: [&str; 8] = [
    "sysctl-read kern.iossupportversion",
    "system-info vfs.disk-space",
    "mach-lookup com.apple.SystemConfiguration.configd",
    "system-info net.link.addr",
    "mach-lookup com.apple.FSEvents",
    "mach-lookup com.apple.DiskArbitration.diskarbitrationd",
    "sysctl-read hw.optional.",
    "sysctl-read hw.cpusubfamily",
];

/// `render_srt_settings`: the SRT settings document for one resolved policy.
pub(super) fn render(paths: &ResolvedPaths, home: &Path) -> Value {
    let credentials: Vec<Value> = paths
        .credential_env_vars
        .iter()
        .map(|credential| {
            json!({
                "name": credential.name,
                "mode": "mask",
                "injectHosts": credential.inject_hosts,
            })
        })
        .collect();
    let mut network = json!({
        "allowedDomains": paths.allowed_domains,
        "deniedDomains": paths.denied_domains,
        "strictAllowlist": true,
        "allowUnixSockets": paths.allow_unix_sockets,
        "allowAllUnixSockets": false,
        // Loopback egress: ghook, gmcp and gcode reach the daemon and hub directly.
        "allowLocalBinding": true,
    });
    if !credentials.is_empty() {
        network["tlsTerminate"] = json!({});
    }
    if paths.provider == "grok" {
        // Grok queries SkyLight flags on its UI thread, including after compact.
        network["allowMachLookup"] = json!(["com.apple.windowserver.active"]);
    }
    let mut settings = json!({
        "network": network,
        "filesystem": {
            "denyRead": paths.deny_read_paths,
            "allowRead": paths.read_paths,
            "allowWrite": paths.write_paths,
            "denyWrite": effective_deny_write(paths, home),
            "allowGitConfig": false,
        },
        "allowPty": true,
        "enableWeakerNestedSandbox": false,
        // Adds only the com.apple.trustd.agent lookup that native TLS verification needs.
        "enableWeakerNetworkIsolation": true,
        "allowAppleEvents": false,
        "ignoreViolations": { "*": IGNORED_VIOLATIONS },
    });
    if !credentials.is_empty() {
        settings["credentials"] = json!({
            "envVars": credentials,
            "allowPlaintextInject": false,
        });
    }
    settings
}

/// `_effective_deny_write`: keep only the write denies that share a subtree with a grant.
/// Writes outside every grant are already denied, and seatbelt compiles each entry.
fn effective_deny_write(paths: &ResolvedPaths, home: &Path) -> Vec<Value> {
    let defaults: Vec<String> = SRT_DEFAULT_WRITE_PATHS
        .iter()
        .map(|path| text(&expand_user(path, home)))
        .collect();
    // SRT grants each default by its realpath as well as its literal spelling.
    let real: Vec<String> = defaults
        .iter()
        .map(|path| text(&resolve_nonstrict(Path::new(path))))
        .collect();
    let grants: Vec<String> = defaults
        .iter()
        .chain(&real)
        .chain(&paths.write_paths)
        .map(|path| subtree_prefix(path))
        .collect();
    let overlaps_grant = |prefix: &str| {
        grants
            .iter()
            .any(|grant| prefix.starts_with(grant) || grant.starts_with(prefix))
    };
    paths
        .deny_write_paths
        .iter()
        .filter(|deny| overlaps_grant(&subtree_prefix(deny)))
        .map(|path| json!(path))
        .chain(
            paths
                .literal_deny_write_paths
                .iter()
                .filter(|deny| overlaps_grant(&format!("{}/", deny.trim_end_matches('/'))))
                .map(|path| json!({ "path": path, "literal": true })),
        )
        .collect()
}

/// `json.dumps(settings, sort_keys=True, separators=(",", ":"))`, as the oracle hashes it.
pub(super) fn canonical_json(value: &Value) -> String {
    dumps(&Json::from(value), CANONICAL).expect("CANONICAL writes every float a Value can hold")
}

#[cfg(test)]
#[path = "settings/tests.rs"]
mod tests;
