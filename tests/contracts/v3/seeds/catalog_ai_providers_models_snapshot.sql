-- Clear the capability snapshot the daemon seeds at boot.
DELETE FROM provider_model_capabilities;
DELETE FROM provider_capability_refresh_state;
-- One durable droid snapshot: a model and the source that produced it.
INSERT INTO provider_model_capabilities (provider, canonical_model, display_name, aliases, available, hidden, is_default, context_length, max_output_tokens, reasoning, supported_efforts, default_effort, latency_class, input_modalities, supports_tools, generation, provenance)
VALUES
  ('droid', 'synthetic-snapshot-model', 'Synthetic snapshot model', '["synthetic-alias"]', true, false, true, 32768, 4096, 'known', '["low", "high"]', 'low', 'fast', '["text"]', true, 3, '{"display_name": {"source_key": "synthetic-source", "source_url": null, "observed_at": "2026-01-01T00:00:00+00:00"}}');
INSERT INTO provider_capability_refresh_state (provider, source_key, source_url, required, generation, state, attempts, last_attempt_at, last_success_at, last_error)
VALUES ('droid', 'synthetic-source', NULL, true, 3, 'ok', 1, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', NULL);
