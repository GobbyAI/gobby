-- One session in the case project with two fixed-time token events, read by the
-- caller's session in the same project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000a51', 'obs_mcp_metrics_usage_ledger_session/seeded', '21000000-0000-4000-8000-000000000002', 'claude', '16bf6032-444e-543d-a2e7-3c9340ac2bb2', 'active', 7, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
INSERT INTO token_events (session_id, project_id, message_id, source, origin, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, api_calls, event_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000a51', '16bf6032-444e-543d-a2e7-3c9340ac2bb2', 'obs_mcp_metrics_usage_ledger_session-m1', 'claude', 'transcript', 'synthetic-model-alpha', 100, 10, 0, 5, 1, '2026-11-20T09:01:00Z'),
  ('0b5f0000-0000-4000-8000-000000000a51', '16bf6032-444e-543d-a2e7-3c9340ac2bb2', 'obs_mcp_metrics_usage_ledger_session-m2', 'claude', 'transcript', 'synthetic-model-alpha', 40, 4, 1, 0, 1, '2026-11-20T09:02:00Z');
