-- Fixed-time token events of two sessions with two sources and two models in the case
-- project.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000401', 'obs_usage_project/seeded-claude', '21000000-0000-4000-8000-000000000002', 'claude', 'edf3642d-7e73-5ea5-8141-d9a83c6dff0a', 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5e0000-0000-4000-8000-000000000402', 'obs_usage_project/seeded-codex', '21000000-0000-4000-8000-000000000002', 'codex', 'edf3642d-7e73-5ea5-8141-d9a83c6dff0a', 'active', 2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO token_events (session_id, project_id, message_id, source, origin, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, api_calls, event_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000401', 'edf3642d-7e73-5ea5-8141-d9a83c6dff0a', 'obs_usage_project-m1', 'claude', 'transcript', 'synthetic-model-alpha', 100, 10, 2, 5, 1, '2026-11-20T09:00:00Z'),
  ('0b5e0000-0000-4000-8000-000000000401', 'edf3642d-7e73-5ea5-8141-d9a83c6dff0a', 'obs_usage_project-m2', 'claude', 'transcript', 'synthetic-model-alpha', 50, 0, 0, 0, 1, '2026-11-20T09:05:00Z'),
  ('0b5e0000-0000-4000-8000-000000000402', 'edf3642d-7e73-5ea5-8141-d9a83c6dff0a', 'obs_usage_project-m3', 'codex', 'transcript', 'synthetic-model-beta', 20, 4, 0, 1, 1, '2026-11-20T09:10:00Z');
