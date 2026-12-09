use gobby_core::telemetry::{Sample, SampleValue, Telemetry};

use super::*;
use crate::adapters::degradation::AdapterDegradationKind;

#[test]
fn adapter_degradation_records_exact_labels_and_excludes_detail() {
    let telemetry = Telemetry::new();
    let record = AdapterDegradation {
        provider: "claude",
        hook_type: "PreToolUse",
        kind: AdapterDegradationKind::DroppedField,
        response_field: "display_content",
        destination_channel: "none",
        detail: Some("synthetic diagnostic one"),
    };
    record_adapter_degradation(&telemetry, record);
    record_adapter_degradation(
        &telemetry,
        AdapterDegradation {
            detail: Some("synthetic diagnostic two"),
            ..record
        },
    );
    assert_eq!(
        telemetry.snapshot(),
        vec![Sample {
            name: "adapter_degradations_total",
            labels: vec![
                ("destination_channel", "none".into()),
                ("hook_type", "PreToolUse".into()),
                ("kind", "dropped_field".into()),
                ("provider", "claude".into()),
                ("response_field", "display_content".into()),
            ],
            value: SampleValue::Counter(2),
        }]
    );
}

#[test]
fn adapter_degradation_defaults_and_wire_kind_names_match_python() {
    use AdapterDegradationKind::*;
    let rows = [
        (DroppedField, "dropped_field"),
        (ReroutedField, "rerouted_field"),
        (ContextPaged, "context_paged"),
        (ReasonCompacted, "reason_compacted"),
        (EmptyBlockSentinel, "empty_block_sentinel"),
        (GracefulError, "graceful_error"),
    ];
    for (kind, wire_kind) in rows {
        let telemetry = Telemetry::new();
        record_adapter_degradation(
            &telemetry,
            AdapterDegradation {
                provider: "codex",
                hook_type: "",
                kind,
                response_field: "",
                destination_channel: "",
                detail: None,
            },
        );
        assert_eq!(
            telemetry.snapshot(),
            vec![Sample {
                name: "adapter_degradations_total",
                labels: vec![
                    ("destination_channel", "none".into()),
                    ("hook_type", "unknown".into()),
                    ("kind", wire_kind.into()),
                    ("provider", "codex".into()),
                    ("response_field", "unknown".into()),
                ],
                value: SampleValue::Counter(1),
            }]
        );
    }
}
