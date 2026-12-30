use std::time::Duration;

use gobby_comms::telegram_adapter::{ChannelConfigWriter, TelegramAdapter};
use gobby_core::postgres_pool::PoolSettings;

use super::*;
use crate::comms_activation::RuntimeView;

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

struct UnusedConfigWriter;

impl ChannelConfigWriter for UnusedConfigWriter {
    fn update(&self, _: Uuid, _: Map<String, Value>) -> BoxFut<'_, Result<(), AdapterError>> {
        panic!("the refused send must leave the adapter unused");
    }
}

#[tokio::test]
async fn attachment_size_admission_validates_session_before_size() {
    let epoch = ConfigEpoch {
        revision: 1,
        active_values: Arc::new(Map::from_iter([(
            "communications.outbound_attachment_limits.telegram".into(),
            json!(7),
        )])),
    };
    let (_config, config) = watch::channel(epoch);
    // The malformed session is refused without a database, and an absent session skips lookup.
    // This lazy pool has no usable socket even if the send accidentally tries to open one.
    let pool = Pool::build(
        "host=/dev/null user=fixture sslmode=disable",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-outbound-admission-test".into(),
            acquire_timeout: Duration::from_millis(100),
        },
    )
    .expect("construct lazy fixture pool");
    let sender = NativeSend::new(NativeSendParts {
        pool: Arc::new(pool),
        machine_id: Uuid::new_v4(),
        channels: Arc::new(RuntimeView::default()),
        config,
        limiter: Arc::default(),
        threads: Arc::new(Mutex::new(ThreadMap::new(1))),
        events: Arc::new(NoEvents),
    });
    let channel = ActiveChannel {
        config: ChannelConfig {
            id: Uuid::new_v4(),
            channel_type: "telegram".into(),
            name: "attachment-admission-fixture".into(),
            enabled: true,
            config_json: Map::new(),
            webhook_secret: None,
        },
        adapter: Arc::new(TelegramAdapter::with_api_root(
            "http://unused.invalid",
            Arc::new(UnusedConfigWriter),
        )),
    };

    let malformed = "invalid-session";
    for (session, expected) in [
        (Some(malformed), unknown_session(malformed)),
        (
            None,
            "File size 8 exceeds telegram limit of 7 bytes".to_owned(),
        ),
    ] {
        let result = sender
            .send_file(
                channel.clone(),
                session,
                "Fixture",
                Map::new(),
                NewFile {
                    filename: "reply.ogg".into(),
                    content_type: "audio/ogg".into(),
                    bytes: vec![0; 8],
                },
            )
            .await;
        let Err(Unsent::Invalid(message)) = result else {
            panic!("expected the attachment send to be refused");
        };
        assert_eq!(message, expected);
    }
}
