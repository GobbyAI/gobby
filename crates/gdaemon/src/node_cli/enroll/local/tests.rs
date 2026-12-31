use super::{LocalEnrollment, OperatorDirectory, Publication};
use anyhow::anyhow;
use gobby_core::durable_file::durable_replace;
use reqwest::Url;
use std::fs;
use uuid::Uuid;

#[test]
fn enrollment_settlement_keeps_referenced_pins() {
    for scenario in ["prior", "committed", "unresolved"] {
        let home = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(home.path()).unwrap();
        let bootstrap = home.join("bootstrap.yaml");
        let tls = home.join("tls");
        fs::create_dir(&tls).unwrap();
        let old_pin = tls.join("hub-old.pem");
        durable_replace(&old_pin, b"prior pin", 0o600).unwrap();
        let minted_id = Uuid::new_v4();
        let pending_pin = tls.join(format!("hub-{minted_id}.pem"));
        durable_replace(&pending_pin, b"new pin", 0o600).unwrap();
        let prior_id = Uuid::new_v4();
        let enrollment = LocalEnrollment {
            home: OperatorDirectory::open(&home).unwrap(),
            tls: Some(OperatorDirectory::open(&tls).unwrap()),
            tls_path: tls,
            hub: Url::parse("https://hub.example.test").unwrap(),
            prior_key_id: Some(prior_id),
        };
        let document = match scenario {
            "prior" => format!("api_key_id: {prior_id}\nhub_cert: {}\n", old_pin.display()),
            "committed" => format!(
                "api_key_id: {minted_id}\nhub_cert: {}\n",
                pending_pin.display()
            ),
            "unresolved" => "[unparseable".to_owned(),
            _ => unreachable!(),
        };
        durable_replace(&bootstrap, document.as_bytes(), 0o600).unwrap();
        let outcome =
            enrollment.settle(minted_id, Some(&pending_pin), anyhow!("write interrupted"));
        match scenario {
            "prior" => {
                assert!(matches!(outcome, Publication::RolledBack(_)));
                assert!(!pending_pin.exists());
            }
            "committed" => {
                assert!(matches!(outcome, Publication::Committed(_)));
                assert_eq!(fs::read(&pending_pin).unwrap(), b"new pin");
            }
            "unresolved" => {
                assert!(matches!(outcome, Publication::Unresolved(_)));
                assert_eq!(fs::read(&pending_pin).unwrap(), b"new pin");
            }
            _ => unreachable!(),
        }
        assert_eq!(fs::read(&old_pin).unwrap(), b"prior pin");
        assert_eq!(fs::read(&bootstrap).unwrap(), document.as_bytes());
    }
}
