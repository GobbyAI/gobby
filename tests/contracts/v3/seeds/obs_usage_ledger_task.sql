-- One task with one closed thirty-minute claim interval of one session, two token events
-- inside the interval and one after it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000701', 'obs_usage_ledger_task/seeded', '21000000-0000-4000-8000-000000000002', 'claude', 'ad9f0a72-7cea-5a03-9688-5404b4988b2c', 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000711', 'ad9f0a72-7cea-5a03-9688-5404b4988b2c', 'Synthetic ledger task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO task_claim_intervals (id, task_id, session_id, claimed_at, released_at)
VALUES ('0b5e0000-0000-4000-8000-000000000721', '0b5e0000-0000-4000-8000-000000000711', '0b5e0000-0000-4000-8000-000000000701', '2026-11-20T10:00:00Z', '2026-11-20T10:30:00Z');
INSERT INTO token_events (session_id, project_id, message_id, source, origin, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, api_calls, event_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000701', 'ad9f0a72-7cea-5a03-9688-5404b4988b2c', 'obs_usage_ledger_task-m1', 'claude', 'transcript', 'synthetic-model-alpha', 60, 6, 0, 0, 1, '2026-11-20T10:05:00Z'),
  ('0b5e0000-0000-4000-8000-000000000701', 'ad9f0a72-7cea-5a03-9688-5404b4988b2c', 'obs_usage_ledger_task-m2', 'claude', 'transcript', 'synthetic-model-alpha', 20, 2, 0, 0, 1, '2026-11-20T10:20:00Z'),
  ('0b5e0000-0000-4000-8000-000000000701', 'ad9f0a72-7cea-5a03-9688-5404b4988b2c', 'obs_usage_ledger_task-m3', 'claude', 'transcript', 'synthetic-model-alpha', 9, 9, 0, 0, 1, '2026-11-20T11:00:00Z');
