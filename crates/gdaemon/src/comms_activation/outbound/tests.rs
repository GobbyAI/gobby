use super::*;

#[test]
fn attachment_size_admission_matches_python_defaults() {
    let epoch = ConfigEpoch::unpublished();
    let mib = 1024 * 1024;
    for (platform, limit) in [
        ("telegram", 50 * mib),
        ("slack", 1024 * mib),
        ("discord", 25 * mib),
        ("email", 25 * mib),
        ("sms", 5 * mib),
        ("teams", 250 * mib),
        ("other", 25 * mib),
    ] {
        assert!(check_attachment_size(&epoch, platform, limit).is_ok());
        assert_over_limit(&epoch, platform, limit + 1, limit);
    }
}

#[test]
fn attachment_size_admission_uses_the_active_platform_limit() {
    let epoch = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([
            (
                "communications.outbound_attachment_limits.telegram".into(),
                json!(7),
            ),
            (
                "communications.outbound_attachment_limits.default".into(),
                json!(9),
            ),
        ])),
    };

    assert!(check_attachment_size(&epoch, "telegram", 7).is_ok());
    assert_over_limit(&epoch, "telegram", 8, 7);
    assert!(check_attachment_size(&epoch, "email", 10).is_ok());
    assert_over_limit(&epoch, "other", 10, 9);
}

fn assert_over_limit(epoch: &ConfigEpoch, platform: &str, size: u64, limit: u64) {
    let result = check_attachment_size(epoch, platform, size);
    let Err(Unsent::Invalid(message)) = result else {
        panic!("expected an attachment-size refusal for {platform}, got {result:?}");
    };
    assert_eq!(
        message,
        format!("File size {size} exceeds {platform} limit of {limit} bytes")
    );
}
