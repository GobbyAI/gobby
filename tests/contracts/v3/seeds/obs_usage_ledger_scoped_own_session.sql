-- One session in the case project with one token event, read with the case project named
-- in the project header.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000901', 'obs_usage_ledger_scoped_own_session/seeded', '21000000-0000-4000-8000-000000000002', 'claude', 'b0993298-69ae-5978-84ad-14ea44511c5a', 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO token_events (session_id, project_id, message_id, source, origin, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, api_calls, event_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000901', 'b0993298-69ae-5978-84ad-14ea44511c5a', 'obs_usage_ledger_scoped_own_session-m1', 'claude', 'transcript', 'synthetic-model-alpha', 12, 3, 0, 0, 1, '2026-11-20T09:00:00Z');
