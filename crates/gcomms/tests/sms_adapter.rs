#[path = "common/fake_http.rs"]
mod fake_http;

use std::path::Path;

use fake_http::{FakeHttp, Reply, Request};
use gobby_comms::adapter::{
    AdapterError, ChannelAdapter, InboundAttachment, InboundDelivery, OutboundAttachment,
    OutboundMessage, SecretLookup,
};
use gobby_comms::model::ChannelConfig;
use gobby_comms::sms::SmsAdapter;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

// Mock values only. The Python capture used httpx.MockTransport at A0 RED
// 73a59eec0807a83d8c419941e97b34e9a8a21a85. Each row includes the capture digest.
const ACCOUNT_SID: &str = "test-account-sid";
const TOKEN: &str = "sm1-fixture-token";
const MEDIA_URL: &str = "https://example.invalid/media?x=a%2Bb&y=2";
const PROVIDER_MARKER: &str = "synthetic-response-marker";

struct Secrets;

impl SecretLookup for Secrets {
    fn resolve(&self, name: &str) -> Option<String> {
        (name == "SM1_TEST").then(|| TOKEN.to_owned())
    }
}

fn config(service: bool) -> ChannelConfig {
    let mut config_json = json!({
        "account_sid": ACCOUNT_SID,
        "auth_token": "$secret:SM1_TEST",
        "from_number": "+1234567890"
    })
    .as_object()
    .expect("fixture config")
    .clone();
    if service {
        config_json.insert("messaging_service_sid".to_owned(), json!("MG12345"));
    }
    ChannelConfig {
        id: Uuid::nil(),
        channel_type: "sms".to_owned(),
        name: "fixture".to_owned(),
        enabled: true,
        config_json,
        webhook_secret: None,
    }
}

fn outbound(content: &str) -> OutboundMessage {
    OutboundMessage {
        platform_destination: "+0987654321".to_owned(),
        content: content.to_owned(),
        content_type: "text".to_owned(),
        platform_thread_id: None,
        id: Some("existing-message-id".to_owned()),
        session_id: None,
        metadata: Map::new(),
    }
}

fn attachment(url: Option<&str>) -> OutboundAttachment {
    OutboundAttachment {
        filename: "x.png".to_owned(),
        content_type: "image/png".to_owned(),
        platform_url: url.map(str::to_owned),
    }
}

fn adapter(fake: &FakeHttp) -> SmsAdapter {
    let root = fake.root();
    let address = root
        .strip_prefix("http://")
        .expect("loopback fake root")
        .parse()
        .expect("loopback socket address");
    SmsAdapter::with_loopback(address).expect("test adapter")
}

fn fixture(name: &str) -> Value {
    let capture = PYTHON_CAPTURE
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(key, capture)| (key == name).then_some(capture))
        .unwrap_or_else(|| panic!("missing oracle case {name}"));
    let (digest, encoded) = capture.split_once(' ').expect("fixture digest and JSON");
    assert_eq!(format!("{:x}", Sha256::digest(encoded.as_bytes())), digest);
    serde_json::from_str(encoded).expect("captured fixture JSON")
}

fn fake_for(case: &Value) -> FakeHttp {
    let mut replies = case["replies"]
        .as_array()
        .expect("fixture replies")
        .iter()
        .map(|reply| {
            Reply::Answer(
                reply[0].as_u64().expect("HTTP status") as u16,
                vec![("content-type", "application/json".to_owned())],
                reply[1].to_string(),
            )
        })
        .collect::<Vec<_>>();
    // Record one unexpected extra request as a test failure rather than letting it hang.
    replies.push(Reply::json(&json!({"sid": "unexpected-request"})));
    FakeHttp::serve(replies)
}

fn assert_wire(requests: &[Request], case: &Value) {
    let expected = case["requests"].as_array().expect("captured requests");
    assert_eq!(requests.len(), expected.len(), "Twilio request count");
    for (request, expected) in requests.iter().zip(expected) {
        let mut form: Map<String, Value> = form_urlencoded::parse(&request.body)
            .into_owned()
            .map(|(key, value)| (key, Value::String(value)))
            .collect();
        if let Some(body) = form.get("Body").and_then(Value::as_str)
            && body.chars().count() > 16
        {
            let chars: Vec<_> = body.chars().collect();
            let projection = json!({
                "length": chars.len(),
                "prefix": chars[..4].iter().collect::<String>(),
                "suffix": chars[chars.len() - 4..].iter().collect::<String>(),
                "sha256": format!("{:x}", Sha256::digest(body.as_bytes())),
            });
            form.remove("Body");
            form.insert("Body_projection".to_owned(), projection);
        }
        assert_eq!(json!(request.method), expected["method"]);
        assert_eq!(json!(request.path), expected["path"]);
        assert_eq!(json!(request.header("authorization")), expected["auth"]);
        assert_eq!(json!(request.header("content-type")), expected["type"]);
        assert_eq!(json!(form), expected["form"]);
    }
}

fn assert_redacted(error: &AdapterError) {
    for output in [error.to_string(), format!("{error:?}")] {
        for secret in [TOKEN, MEDIA_URL, PROVIDER_MARKER, "+0987654321"] {
            assert!(
                !output.contains(secret),
                "adapter error leaked fixture data"
            );
        }
        assert!(
            !output.contains("dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg=="),
            "adapter error leaked Basic authorization"
        );
    }
}

#[tokio::test]
async fn connect_validates_configuration_without_io() {
    let fake = FakeHttp::serve(vec![Reply::json(&json!({}))]);
    let adapter = adapter(&fake);
    assert!(adapter.supports_webhooks());
    assert!(!adapter.supports_polling());

    for (key, rejected) in [
        ("account_sid", ""),
        ("account_sid", "bad/sid"),
        ("account_sid", ".."),
        ("account_sid", "bad%2Fsid"),
        ("auth_token", "$secret:MISSING"),
        ("auth_token", "unresolved-bare-value"),
        ("from_number", ""),
    ] {
        let mut invalid = config(false);
        invalid.config_json.insert(key.to_owned(), json!(rejected));
        assert!(
            matches!(
                adapter.connect(&invalid, &Secrets).await,
                Err(AdapterError::Config(_))
            ),
            "accepted invalid {key} {rejected:?}"
        );
    }
    assert!(matches!(
        SmsAdapter::with_loopback("192.0.2.10:80".parse().expect("test address")),
        Err(AdapterError::Config(_))
    ));
    for reference in ["$secret:SM1_TEST", "SM1_TEST"] {
        let mut resolved = config(false);
        resolved
            .config_json
            .insert("auth_token".to_owned(), json!(reference));
        adapter
            .connect(&resolved, &Secrets)
            .await
            .expect("resolved secret name");
    }
    adapter.disconnect().await.expect("disconnect");
    adapter.disconnect().await.expect("second disconnect");
    assert!(matches!(
        adapter.outbound(&outbound("offline")).await,
        Err(AdapterError::Config(_))
    ));
    assert!(fake.finish().is_empty());
}

#[tokio::test]
async fn sends_text_with_python_wire_shape() {
    for (name, body, service) in [
        ("sms_text", "Hello world".to_owned(), false),
        ("sms_split", format!("{} tail", "é".repeat(1600)), true),
        ("sms_empty", String::new(), false),
        ("sms_integer_sid", "hello".to_owned(), false),
    ] {
        let case = fixture(name);
        let fake = fake_for(&case);
        let adapter = adapter(&fake);
        adapter
            .connect(&config(service), &Secrets)
            .await
            .expect("connected");
        let result = adapter.outbound(&outbound(&body)).await;
        if name == "sms_integer_sid" {
            assert!(matches!(result, Err(AdapterError::Platform(_))));
        } else {
            assert_eq!(json!(result.expect("SMS send")), case["return"], "{name}");
        }
        assert_wire(&fake.finish(), &case);
    }
}

#[tokio::test]
async fn stops_after_failed_chunk() {
    for name in ["sms_missing_sid", "sms_http_error"] {
        let case = fixture(name);
        let fake = fake_for(&case);
        let adapter = adapter(&fake);
        adapter
            .connect(&config(false), &Secrets)
            .await
            .expect("connected");
        let content = format!("{} tail", "é".repeat(1600));
        let error = adapter
            .outbound(&outbound(&content))
            .await
            .expect_err("failed send");
        assert!(
            matches!(error, AdapterError::Platform(_)),
            "{name}: {error}"
        );
        assert_redacted(&error);
        assert_wire(&fake.finish(), &case);
    }
}

#[tokio::test]
async fn sends_mms_with_python_wire_shape() {
    for (name, body, service, url) in [
        ("mms_caption", "A + B & C", true, Some(MEDIA_URL)),
        ("mms_no_caption", "", false, Some(MEDIA_URL)),
        ("mms_integer_sid", "", false, Some(MEDIA_URL)),
        ("mms_no_url", "hi", false, None),
        ("mms_empty_url", "hi", false, Some("")),
    ] {
        let case = fixture(name);
        let fake = fake_for(&case);
        let sms = adapter(&fake);
        sms.connect(&config(service), &Secrets)
            .await
            .expect("connected");
        let dir = tempfile::tempdir().expect("scratch directory");
        let nonexistent = dir.path().join("absent.png");
        let result = sms
            .send_attachment(&outbound(body), &attachment(url), &nonexistent)
            .await;
        if case.get("error").is_some() {
            let error = result.expect_err("missing media URL");
            assert!(matches!(error, AdapterError::Platform(_)));
            assert_redacted(&error);
        } else {
            assert_eq!(json!(result.expect("MMS send")), case["return"], "{name}");
        }
        assert!(!nonexistent.exists());
        assert_wire(&fake.finish(), &case);
    }

    let fake = FakeHttp::serve(vec![Reply::Answer(
        403,
        Vec::new(),
        format!("{TOKEN} {MEDIA_URL} {PROVIDER_MARKER}"),
    )]);
    let sms = adapter(&fake);
    sms.connect(&config(false), &Secrets)
        .await
        .expect("connected");
    let error = sms
        .send_attachment(
            &outbound(""),
            &attachment(Some(MEDIA_URL)),
            Path::new("absent.png"),
        )
        .await
        .expect_err("MMS provider rejection");
    assert!(matches!(error, AdapterError::Platform(_)));
    assert_redacted(&error);
    assert_eq!(fake.finish().len(), 1);

    let inbound = InboundAttachment {
        platform_file_id: MEDIA_URL.to_owned(),
        filename: None,
        content_type: None,
        media_type: None,
    };
    assert!(matches!(
        sms.fetch_attachment(&inbound, Path::new("absent.png"), 1000)
            .await,
        Err(AdapterError::Unsupported)
    ));
}

#[test]
fn attachment_debug_omits_media_url() {
    let debug = format!("{:?}", attachment(Some(MEDIA_URL)));
    assert!(debug.contains("x.png"));
    assert!(debug.contains("image/png"));
    assert!(!debug.contains(MEDIA_URL));
}

#[tokio::test]
async fn normalizes_twilio_forms() {
    let sms = SmsAdapter::new();
    for name in [
        "sms_identity",
        "sms_media_only",
        "sms_zero_media",
        "sms_negative_media",
        "sms_invalid_media",
        "sms_repeated",
        "sms_missing_from",
        "sms_bad_utf8",
    ] {
        let case = fixture(name);
        let payload = hex::decode(case["input_hex"].as_str().expect("captured form"))
            .expect("hexadecimal form bytes");
        let result = sms
            .inbound(InboundDelivery::Pushed {
                payload: &payload,
                headers: &[],
            })
            .await;
        if case.get("error").is_some() {
            assert!(matches!(result, Err(AdapterError::Malformed)), "{name}");
            continue;
        }
        let messages = result.expect("verified form");
        let got: Vec<_> = messages
            .iter()
            .map(|message| {
                let sender = message.sender.as_ref().expect("SMS sender identity");
                assert_eq!(message.platform_destination, sender.platform_user_id);
                assert_eq!(
                    sender.display_name.as_deref(),
                    Some(sender.platform_user_id.as_str())
                );
                assert!(message.platform_thread_id.is_none());
                assert!(message.attachments.is_empty());
                json!({
                    "content": message.content,
                    "content_type": message.content_type,
                    "identity_id": sender.platform_user_id,
                    "metadata": message.metadata,
                    "sid": message.platform_message_id,
                })
            })
            .collect();
        assert_eq!(json!(got), case["messages"], "{name}");
    }

    for (keyword, action) in [
        ("STOP", "opt_out"),
        ("UNSUBSCRIBE", "opt_out"),
        ("CANCEL", "opt_out"),
        ("END", "opt_out"),
        ("QUIT", "opt_out"),
        ("START", "opt_in"),
        ("UNSTOP", "opt_in"),
        ("YES", "opt_in"),
    ] {
        let payload = format!("From=%2B1&Body={keyword}");
        let messages = sms
            .inbound(InboundDelivery::Pushed {
                payload: payload.as_bytes(),
                headers: &[],
            })
            .await
            .expect("verified form");
        assert_eq!(messages.len(), 1, "{keyword}");
        assert_eq!(messages[0].content, keyword);
        assert_eq!(messages[0].metadata["opt_out_action"], json!(action));
    }
    assert!(
        sms.inbound(InboundDelivery::Poll)
            .await
            .expect("poll")
            .is_empty()
    );
    sms.acknowledge(&[]).await.expect("acknowledge");
}

const PYTHON_CAPTURE: &str = r#"
sms_text 03d7c1f31146a244fda7027daf0f62425c1332953ae542021ce6d7b23e187e27 {"replies":[[201,{"sid":"SM12345"}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"Body":"Hello world","From":"+1234567890","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}],"return":"SM12345"}
sms_split 10e082fd4c721569bdd3cb7f887ed78b30cfdad7269b6fd9eacfc1f5def83c12 {"replies":[[201,{"sid":"SMA"}],[201,{"sid":"SMB"}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"Body_projection":{"length":1600,"prefix":"\u00e9\u00e9\u00e9\u00e9","sha256":"7f043085fb2d713f54ed7683164be6670e0e9441df5cf1064fed46c2fd0c11ff","suffix":"\u00e9\u00e9\u00e9\u00e9"},"MessagingServiceSid":"MG12345","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"},{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"Body":"tail","MessagingServiceSid":"MG12345","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}],"return":"SMB"}
sms_empty 254ad8113512c60e1683dba846ff03d5584189e6cd9ce182dfc6a32a2f4d68be {"replies":[[201,{"sid":null}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"Body":"","From":"+1234567890","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}],"return":null}
sms_integer_sid d40694ea89fb6fd37bc492162df94556b310c949d942063be903835bf030d242 {"replies":[[201,{"sid":42}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"Body":"hello","From":"+1234567890","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}],"return":42}
sms_missing_sid dba209a1b3dd2d5650d14979840a5a5602314b97d7c359baba17ee48082e5caa {"error":"ValueError","replies":[[201,{"error":"synthetic-response-marker"}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"Body_projection":{"length":1600,"prefix":"\u00e9\u00e9\u00e9\u00e9","sha256":"7f043085fb2d713f54ed7683164be6670e0e9441df5cf1064fed46c2fd0c11ff","suffix":"\u00e9\u00e9\u00e9\u00e9"},"From":"+1234567890","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}]}
sms_http_error 13c353b677962bf69f12cda57283fc41c81c81acf729fb4f8d7484406b9f0301 {"error":"HTTPStatusError","replies":[[403,{"error":"synthetic-response-marker"}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"Body_projection":{"length":1600,"prefix":"\u00e9\u00e9\u00e9\u00e9","sha256":"7f043085fb2d713f54ed7683164be6670e0e9441df5cf1064fed46c2fd0c11ff","suffix":"\u00e9\u00e9\u00e9\u00e9"},"From":"+1234567890","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}]}
mms_caption 0c372521d77b3da1e6f8fa0b7c3c9b8ab4fb399e720e2a42bff21d9ed7491548 {"replies":[[201,{"sid":"SMMMS"}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"Body":"A + B & C","MediaUrl":"https://example.invalid/media?x=a%2Bb&y=2","MessagingServiceSid":"MG12345","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}],"return":"SMMMS"}
mms_no_caption 847c00eec45517217f44fe4c6021a7dd2f5cfe80153e8b0d321873705db4cdae {"replies":[[201,{"sid":null}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"From":"+1234567890","MediaUrl":"https://example.invalid/media?x=a%2Bb&y=2","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}],"return":"None"}
mms_integer_sid 2e26395812ba22a3a8916e687fe8fac1856bdee4429b40fbcd3309f83e631394 {"replies":[[201,{"sid":42}]],"requests":[{"auth":"Basic dGVzdC1hY2NvdW50LXNpZDpzbTEtZml4dHVyZS10b2tlbg==","form":{"From":"+1234567890","MediaUrl":"https://example.invalid/media?x=a%2Bb&y=2","To":"+0987654321"},"host":"api.twilio.com","method":"POST","path":"/2010-04-01/Accounts/test-account-sid/Messages.json","type":"application/x-www-form-urlencoded"}],"return":"42"}
mms_no_url d6daad658b0c9b562357301f5767760c0a4dcbfdf3ead3459d94ca1761bf8ab4 {"error":"ValueError","replies":[],"requests":[]}
mms_empty_url d6daad658b0c9b562357301f5767760c0a4dcbfdf3ead3459d94ca1761bf8ab4 {"error":"ValueError","replies":[],"requests":[]}
sms_identity 49660eadd3a61b5cef102af60a9c246cdf3cdde79272e37e2f2fc7480aaa6f1d {"input_hex":"46726f6d3d253242313535353132333435363726546f3d253242313535353736353433323126426f64793d68656c6c6f264d6573736167655369643d534d31","messages":[{"content":"hello","content_type":"text","identity_id":"+15551234567","metadata":{"Body":"hello","From":"+15551234567","MessageSid":"SM1","To":"+15557654321","external_username":"+15551234567","opt_out_action":null,"platform_channel_id":"+15551234567"},"sid":"SM1"}]}
sms_media_only a2b7aeaddec9ec61586e5c1b3e6b8c88d13e465186a71c749b4d0ecdecf8fdda {"input_hex":"46726f6d3d2532423126426f64793d264e756d4d656469613d2532422545462542432539315f254439254132264d6564696155726c303d68747470732533412532462532466578616d706c652e696e76616c696425324678","messages":[{"content":"","content_type":"text","identity_id":"+1","metadata":{"Body":"","From":"+1","MediaUrl0":"https://example.invalid/x","NumMedia":"+\uff11_\u0662","external_username":"+1","opt_out_action":null,"platform_channel_id":"+1"},"sid":null}]}
sms_zero_media f8853daecf9e36d57c225cd00b3ecb0996dd7edf9d2f4646f5f62b479b3a1cb8 {"input_hex":"46726f6d3d2532423126426f64793d264e756d4d656469613d2545462542432539305f254439254130","messages":[]}
sms_negative_media f3eeace25d31b9129371ee97d65b37cd54aca9eed34ed1a0846272d73471bad8 {"input_hex":"46726f6d3d2532423126426f64793d264e756d4d656469613d2d31","messages":[]}
sms_invalid_media d13de453badc25e99072e3b17a2d380876a307c3ff0277210f926da703a036d5 {"input_hex":"46726f6d3d2532423126426f64793d264e756d4d656469613d315f5f32","messages":[]}
sms_repeated e07ff2ffdac476a0cbc1c3edab8baf353c693cf1845c9da3ce02ff14c8dbbfd1 {"input_hex":"46726f6d3d6f6c642646726f6d3d2532423126426f64793d6f6c6426426f64793d2b73546f502b264d6573736167655369643d26426c616e6b3d2642617265266f70745f6f75745f616374696f6e3d6e6f2665787465726e616c5f757365726e616d653d6e6f26706c6174666f726d5f6368616e6e656c5f69643d6e6f","messages":[{"content":" sToP ","content_type":"text","identity_id":"+1","metadata":{"Bare":"","Blank":"","Body":" sToP ","From":"+1","MessageSid":"","external_username":"+1","opt_out_action":"opt_out","platform_channel_id":"+1"},"sid":""}]}
sms_missing_from d3c7afbe4d89949c715d36a1aac9c81864d6743873211e9e9ee9e8df9e2fef2b {"input_hex":"426f64793d68656c6c6f","messages":[]}
sms_bad_utf8 b2ccc187a1b0c4ea737eab86d025cdbea0b6f8d643da48f00b17dc259c23d875 {"error":"UnicodeDecodeError","input_hex":"46726f6d3d2532423126426f64793dff"}
"#;
