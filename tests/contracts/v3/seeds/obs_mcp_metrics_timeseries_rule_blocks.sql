-- Two tool-call events and one blocking rule event of one fixed session id, all at the
-- same instant half an hour ago, so they fall in one bucket.
INSERT INTO metrics_events (event_type, project_id, session_id, server_name, name, success, latency_ms, result, created_at)
VALUES
  ('tool_call', NULL, '0b5f0000-0000-4000-8000-000000000a92', 'synthetic-server-alpha', 'synthetic_tool_alpha', true, 10.0, NULL, date_trunc('minute', now()) - interval '30 minutes'),
  ('tool_call', NULL, '0b5f0000-0000-4000-8000-000000000a92', 'synthetic-server-alpha', 'synthetic_tool_alpha', false, 30.0, NULL, date_trunc('minute', now()) - interval '30 minutes'),
  ('rule_eval', NULL, '0b5f0000-0000-4000-8000-000000000a92', NULL, 'synthetic-rule-alpha', true, 2.0, 'block', date_trunc('minute', now()) - interval '30 minutes');
