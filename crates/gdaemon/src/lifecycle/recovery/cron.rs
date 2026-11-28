//! The cron slot's op and its reply: the cron startup reconcile, sent by the driver in the
//! `CronScheduler` slot by slot name, and the typed output it answers with.
//!
//! The op runs in the worker in one admission-locked transaction: a spawn-identity pre-pass
//! links or holds each unlinked agent spawn row, then Python's reconcile interrupts and
//! requeues what is left. Its reply is the encoded `CronReconcileOutput` dataclass.

use serde::Deserialize;
use serde_json::Value;

use crate::lifecycle::worker_handshake::ProtocolViolation;

/// The worker op the `CronScheduler` slot sends. It takes no params.
pub const CRON_RECONCILE_OP: &str = "cron.startup_reconcile";
/// The reason a reply that does not decode fails the cron slot with.
pub const CRON_RECONCILE_MALFORMED: &str = "cron_reconcile_malformed";
/// The tag the worker's encoder puts on the op's result.
const OUTPUT_TYPE: &str = "CronReconcileOutput";

/// One unlinked cron run the pre-pass held as failed instead of linking it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct HeldRun {
    pub cron_run_id: String,
    pub reason: String,
    pub candidates: Vec<String>,
}

impl HeldRun {
    /// The hold as the gated groups' statuses show it: `<run id>:<reason>:<candidate ids>`,
    /// the candidates comma-separated as in the held row's error.
    pub fn status_line(&self) -> String {
        format!(
            "{}:{}:{}",
            self.cron_run_id,
            self.reason,
            self.candidates.join(",")
        )
    }
}

/// What one cron startup reconcile did.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct CronReconcileOutput {
    pub linked: u32,
    pub held: Vec<HeldRun>,
    pub interrupted: u32,
    pub requeued: u32,
}

/// Decodes the op's reply. It must carry the output's dataclass tag and every field with its
/// type.
pub fn decode_cron_output(value: &Value) -> Result<CronReconcileOutput, ProtocolViolation> {
    if value.get("_type").and_then(Value::as_str) != Some(OUTPUT_TYPE) {
        return Err(ProtocolViolation::Malformed);
    }
    serde_json::from_value(value.clone()).map_err(|_| ProtocolViolation::Malformed)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_encoded_output_decodes_with_its_held_runs() {
        let reply = json!({
            "linked": 1,
            "held": [{"cron_run_id": "run-1", "reason": "ambiguous", "candidates": ["a", "b"]}],
            "interrupted": 2,
            "requeued": 1,
            "_type": "CronReconcileOutput",
        });
        assert_eq!(
            decode_cron_output(&reply),
            Ok(CronReconcileOutput {
                linked: 1,
                held: vec![HeldRun {
                    cron_run_id: "run-1".to_owned(),
                    reason: "ambiguous".to_owned(),
                    candidates: vec!["a".to_owned(), "b".to_owned()],
                }],
                interrupted: 2,
                requeued: 1,
            })
        );
    }

    #[test]
    fn a_reply_without_the_tag_or_with_a_mistyped_field_is_malformed() {
        let untagged = json!({"linked": 0, "held": [], "interrupted": 0, "requeued": 0});
        let mistyped = json!({
            "_type": "CronReconcileOutput",
            "linked": 0,
            "held": [{"cron_run_id": "run-1", "reason": "ambiguous"}],
            "interrupted": 0,
            "requeued": 0,
        });
        for reply in [untagged, mistyped, json!(null)] {
            assert_eq!(
                decode_cron_output(&reply),
                Err(ProtocolViolation::Malformed),
                "{reply}"
            );
        }
    }
}
