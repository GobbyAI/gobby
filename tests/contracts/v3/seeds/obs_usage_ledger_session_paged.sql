-- One session in the case project with three fixed-time token events, each with a
-- message id, and one reported run.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000601', 'obs_usage_ledger_session_paged/seeded', '21000000-0000-4000-8000-000000000002', 'claude', '342126d3-3c97-5e7b-b0c9-57ef6070462f', 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO token_events (session_id, project_id, message_id, source, origin, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, api_calls, event_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000601', '342126d3-3c97-5e7b-b0c9-57ef6070462f', 'obs_usage_ledger_session_paged-m1', 'claude', 'transcript', 'synthetic-model-alpha', 100, 10, 0, 5, 1, '2026-11-20T09:01:00Z'),
  ('0b5e0000-0000-4000-8000-000000000601', '342126d3-3c97-5e7b-b0c9-57ef6070462f', 'obs_usage_ledger_session_paged-m2', 'claude', 'transcript', 'synthetic-model-alpha', 40, 4, 1, 0, 1, '2026-11-20T09:02:00Z'),
  ('0b5e0000-0000-4000-8000-000000000601', '342126d3-3c97-5e7b-b0c9-57ef6070462f', 'obs_usage_ledger_session_paged-m3', 'claude', 'transcript', 'synthetic-model-alpha', 10, 1, 0, 0, 1, '2026-11-20T09:03:00Z');
INSERT INTO session_reported_usage (session_id, run_key, source, cost_unit, cost_amount, api_duration_ms, wall_duration_ms, started_at, observed_at, model_usage)
VALUES
  ('0b5e0000-0000-4000-8000-000000000601', 'synthetic-run-1', 'claude', 'usd', 0.25, 1200, 3000, '2026-11-20T09:00:00Z', '2026-11-20T09:30:00Z', '{}');
