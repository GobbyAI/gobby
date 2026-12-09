//! Manager-owned response diagnostics.

use gobby_core::telemetry::Telemetry;

use crate::adapters::degradation::{AdapterDegradation, AdapterDegradationKind};

#[cfg(test)]
mod tests;

/// Record one adapter translation diagnostic.
pub fn record_adapter_degradation(telemetry: &Telemetry, degradation: AdapterDegradation<'_>) {
    let kind = match degradation.kind {
        AdapterDegradationKind::DroppedField => "dropped_field",
        AdapterDegradationKind::ReroutedField => "rerouted_field",
        AdapterDegradationKind::ContextPaged => "context_paged",
        AdapterDegradationKind::ReasonCompacted => "reason_compacted",
        AdapterDegradationKind::EmptyBlockSentinel => "empty_block_sentinel",
        AdapterDegradationKind::GracefulError => "graceful_error",
    };
    let hook_type = or_default(degradation.hook_type, "unknown");
    let response_field = or_default(degradation.response_field, "unknown");
    let destination_channel = or_default(degradation.destination_channel, "none");
    telemetry.inc_counter(
        "adapter_degradations_total",
        &[
            ("provider", degradation.provider),
            ("hook_type", hook_type),
            ("kind", kind),
            ("response_field", response_field),
            ("destination_channel", destination_channel),
        ],
        1,
    );
    tracing::debug!(
        kind,
        provider = degradation.provider,
        hook_type,
        response_field,
        destination_channel,
        detail = degradation.detail.unwrap_or_default(),
        "adapter degradation"
    );
}

fn or_default<'a>(value: &'a str, fallback: &'a str) -> &'a str {
    if value.is_empty() { fallback } else { value }
}
