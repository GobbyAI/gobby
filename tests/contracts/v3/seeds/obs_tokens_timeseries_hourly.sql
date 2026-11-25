-- Four fixed-time token events of one session in the case project, two in one
-- half hour, one in the next half hour, one in the next hour and one two hours later.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000201', 'obs_tokens_timeseries_hourly/seeded', '21000000-0000-4000-8000-000000000002', 'claude', 'e7fd2384-cb02-5d67-b437-118b276bcfcb', 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO token_events (session_id, project_id, message_id, source, origin, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, api_calls, event_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000201', 'e7fd2384-cb02-5d67-b437-118b276bcfcb', 'obs_tokens_timeseries_hourly-m1', 'claude', 'transcript', 'synthetic-model-alpha', 100, 20, 0, 0, 1, '2026-11-20T09:10:00Z'),
  ('0b5e0000-0000-4000-8000-000000000201', 'e7fd2384-cb02-5d67-b437-118b276bcfcb', 'obs_tokens_timeseries_hourly-m2', 'claude', 'transcript', 'synthetic-model-alpha', 50, 10, 0, 0, 1, '2026-11-20T09:40:00Z'),
  ('0b5e0000-0000-4000-8000-000000000201', 'e7fd2384-cb02-5d67-b437-118b276bcfcb', 'obs_tokens_timeseries_hourly-m3', 'claude', 'transcript', 'synthetic-model-alpha', 30, 5, 0, 0, 1, '2026-11-20T10:05:00Z'),
  ('0b5e0000-0000-4000-8000-000000000201', 'e7fd2384-cb02-5d67-b437-118b276bcfcb', 'obs_tokens_timeseries_hourly-m4', 'claude', 'transcript', 'synthetic-model-alpha', 7, 3, 0, 0, 1, '2026-11-20T12:00:00Z');
