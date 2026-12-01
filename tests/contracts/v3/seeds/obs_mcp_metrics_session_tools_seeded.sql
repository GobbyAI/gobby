-- Four tool-call events of one fixed session id: three of one tool, one failed.
INSERT INTO metrics_events (event_type, project_id, session_id, server_name, name, success, latency_ms, result, created_at)
VALUES
  ('tool_call', NULL, '0b5f0000-0000-4000-8000-000000000a61', 'synthetic-server-alpha', 'synthetic_tool_alpha', true, 10.0, NULL, now() - interval '30 minutes'),
  ('tool_call', NULL, '0b5f0000-0000-4000-8000-000000000a61', 'synthetic-server-alpha', 'synthetic_tool_alpha', true, 20.0, NULL, now() - interval '29 minutes'),
  ('tool_call', NULL, '0b5f0000-0000-4000-8000-000000000a61', 'synthetic-server-alpha', 'synthetic_tool_alpha', false, 30.0, NULL, now() - interval '28 minutes'),
  ('tool_call', NULL, '0b5f0000-0000-4000-8000-000000000a61', 'synthetic-server-beta', 'synthetic_tool_gamma', true, 5.0, NULL, now() - interval '27 minutes');
