-- Two token events of one session in the case project inside the last thirty days. The
-- case runs on its own daemon because the report counts every project's events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000a41', 'obs_mcp_metrics_usage_report_seeded/seeded', '21000000-0000-4000-8000-000000000002', 'claude', '334eb2d7-a4ad-56ca-8e49-3d3c507cfb1a', 'active', 7, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
INSERT INTO token_events (session_id, project_id, message_id, source, origin, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, api_calls, event_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000a41', '334eb2d7-a4ad-56ca-8e49-3d3c507cfb1a', 'obs_mcp_metrics_usage_report_seeded-m1', 'claude', 'transcript', 'synthetic-model-alpha', 100, 10, 2, 5, 1, now() - interval '2 days'),
  ('0b5f0000-0000-4000-8000-000000000a41', '334eb2d7-a4ad-56ca-8e49-3d3c507cfb1a', 'obs_mcp_metrics_usage_report_seeded-m2', 'claude', 'transcript', 'synthetic-model-alpha', 40, 4, 0, 0, 1, now() - interval '1 day');
