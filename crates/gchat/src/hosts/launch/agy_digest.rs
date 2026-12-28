use gobby_core::child::ProviderEnvironment;
use sha2::{Digest, Sha256};

use super::{SandboxPolicy, SandboxSnapshot};

pub fn hook_registration_hash(bytes: &[u8]) -> [u8; 32] {
    digest(b"agy-hook-registration", [bytes])
}

pub fn hook_environment_hash(environment: &ProviderEnvironment) -> [u8; 32] {
    let fields = environment
        .iter()
        .flat_map(|(key, value)| [key.as_encoded_bytes(), value.as_encoded_bytes()]);
    digest(b"agy-hook-environment", fields)
}

pub fn sandbox_policy_hash(sandbox: &SandboxSnapshot) -> [u8; 32] {
    match &sandbox.policy {
        SandboxPolicy::Disabled => digest(b"agy-sandbox-disabled", []),
        SandboxPolicy::Enabled(policy) => {
            let mut policy = policy.clone();
            policy.sort_all_objects();
            let policy_json = policy.to_string();
            digest(
                b"agy-sandbox-enabled",
                [sandbox.policy_hash.as_bytes(), policy_json.as_bytes()],
            )
        }
    }
}

fn digest<'a>(tag: &'a [u8], fields: impl IntoIterator<Item = &'a [u8]>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for field in std::iter::once(tag).chain(fields) {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field);
    }
    hash.finalize().into()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const REGISTRATION: [u8; 32] = [
        0x4f, 0x78, 0x4b, 0x6d, 0x0b, 0x06, 0xb5, 0xd8, 0x13, 0xe7, 0x93, 0x07, 0x0a, 0x6b, 0xce,
        0x12, 0x65, 0xba, 0x99, 0xa0, 0x31, 0x48, 0x66, 0xca, 0xe5, 0xcc, 0x83, 0x83, 0x38, 0xb2,
        0x86, 0x14,
    ];
    const ENVIRONMENT: [u8; 32] = [
        0x7b, 0xcb, 0x63, 0x69, 0x92, 0x71, 0xf8, 0xd8, 0x9d, 0x44, 0x7c, 0xd7, 0x19, 0x7f, 0xc5,
        0x82, 0xa3, 0x73, 0x86, 0x23, 0x84, 0xbd, 0xf6, 0x73, 0x12, 0x66, 0x97, 0x79, 0xcf, 0xe0,
        0x09, 0x4e,
    ];
    const ENABLED: [u8; 32] = [
        0x08, 0x62, 0x31, 0xbc, 0xd2, 0x8e, 0xc3, 0x10, 0x6c, 0x04, 0xa3, 0x91, 0xe4, 0x8e, 0x15,
        0xc3, 0xee, 0x0d, 0x3f, 0x6d, 0xbf, 0xdc, 0xc5, 0xcd, 0x7a, 0x46, 0x1c, 0x78, 0x5d, 0x0e,
        0x94, 0xb7,
    ];
    const DISABLED: [u8; 32] = [
        0xba, 0x76, 0x8e, 0xbc, 0x33, 0x08, 0x49, 0xa9, 0x9e, 0x5b, 0xb2, 0xa3, 0x68, 0xe8, 0x33,
        0x29, 0xf2, 0x30, 0xec, 0x69, 0x18, 0xfd, 0xb6, 0x74, 0x26, 0x53, 0x49, 0x7c, 0x29, 0x06,
        0x7d, 0x29,
    ];

    #[test]
    fn registration_hash_matches_fixed_vector() {
        assert_eq!(hook_registration_hash(b"fixture"), REGISTRATION);
    }

    #[test]
    fn environment_hash_matches_fixed_vector() {
        let environment = [("Z".into(), "".into()), ("A".into(), "bc".into())].into();
        assert_eq!(hook_environment_hash(&environment), ENVIRONMENT);
    }

    #[test]
    fn environment_hash_keeps_key_and_value_boundaries() {
        let first = [("A".into(), "bc".into())].into();
        let second = [("Ab".into(), "c".into())].into();
        assert_ne!(
            hook_environment_hash(&first),
            hook_environment_hash(&second)
        );
    }

    #[test]
    fn sandbox_policy_hash_matches_enabled_and_disabled_vectors() {
        let enabled = SandboxSnapshot {
            policy_hash: "policy-v1".into(),
            policy: SandboxPolicy::Enabled(json!({"write": false})),
        };
        assert_eq!(sandbox_policy_hash(&enabled), ENABLED);
        let disabled = SandboxSnapshot {
            policy_hash: "unused".into(),
            policy: SandboxPolicy::Disabled,
        };
        assert_eq!(sandbox_policy_hash(&disabled), DISABLED);
    }

    #[test]
    fn sandbox_policy_hash_ignores_nested_object_order_but_retains_values() {
        let snapshot = |policy| SandboxSnapshot {
            policy_hash: "policy-v1".into(),
            policy: SandboxPolicy::Enabled(policy),
        };
        let first = snapshot(json!({"list": [2, 1], "nested": {"a": 1, "z": 2}}));
        let reordered = snapshot(json!({"nested": {"z": 2, "a": 1}, "list": [2, 1]}));
        let changed = snapshot(json!({"nested": {"a": 3, "z": 2}, "list": [2, 1]}));
        let reordered_array = snapshot(json!({"nested": {"a": 1, "z": 2}, "list": [1, 2]}));
        let missing_key = snapshot(json!({"nested": {"a": 1}, "list": [2, 1]}));
        let expected = sandbox_policy_hash(&first);
        assert_eq!(expected, sandbox_policy_hash(&reordered));
        assert_ne!(expected, sandbox_policy_hash(&changed));
        assert_ne!(expected, sandbox_policy_hash(&reordered_array));
        assert_ne!(expected, sandbox_policy_hash(&missing_key));
    }

    #[test]
    fn empty_registration_environment_and_disabled_policy_use_separate_tags() {
        let registration = hook_registration_hash(b"");
        let environment = hook_environment_hash(&ProviderEnvironment::default());
        let sandbox = sandbox_policy_hash(&SandboxSnapshot {
            policy_hash: String::new(),
            policy: SandboxPolicy::Disabled,
        });
        assert_ne!(registration, environment);
        assert_ne!(registration, sandbox);
        assert_ne!(environment, sandbox);
    }
}
