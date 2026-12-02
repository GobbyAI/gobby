-- Clear the capability snapshot the daemon seeds at boot.
DELETE FROM provider_model_capabilities;
DELETE FROM provider_capability_refresh_state;
-- Two droid models: one with a matrix context length, one whose context length comes only
-- from the model metadata table.
INSERT INTO provider_model_capabilities (provider, canonical_model, display_name, aliases, available, hidden, is_default, context_length, max_output_tokens, reasoning, supported_efforts, default_effort, latency_class, input_modalities, supports_tools, generation, provenance)
VALUES
  ('droid', 'synthetic-ctx-matrix', 'Synthetic ctx matrix', '[]', true, false, false, 4096, NULL, 'unknown', '[]', NULL, NULL, '["text"]', NULL, 1, '{}'),
  ('droid', 'synthetic-ctx-metadata', 'Synthetic ctx metadata', '[]', true, false, false, NULL, NULL, 'unknown', '[]', NULL, NULL, '["text"]', NULL, 1, '{}')
ON CONFLICT DO NOTHING;
INSERT INTO model_metadata (model, context_length, max_completion_tokens, reasoning_present, reasoning_supported_efforts, reasoning_default_effort, reasoning_default_enabled, reasoning_mandatory, source)
VALUES ('synthetic-ctx-metadata', 8192, NULL, false, NULL, NULL, NULL, NULL, 'registry'),
  ('synthetic-ctx-matrix', 2048, NULL, false, NULL, NULL, NULL, NULL, 'registry')
ON CONFLICT DO NOTHING;
