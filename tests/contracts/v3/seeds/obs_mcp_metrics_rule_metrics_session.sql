-- Three blocking rule evaluations of two synthetic rules for one fixed session id, an hour
-- inside the window.
INSERT INTO metrics_events (event_type, project_id, session_id, server_name, name, success, latency_ms, result, created_at)
VALUES
  ('rule_eval', NULL, '0b5f0000-0000-4000-8000-000000000a71', NULL, 'synthetic-rule-alpha', true, 2.0, 'block', now() - interval '60 minutes'),
  ('rule_eval', NULL, '0b5f0000-0000-4000-8000-000000000a71', NULL, 'synthetic-rule-alpha', true, 4.0, 'block', now() - interval '61 minutes'),
  ('rule_eval', NULL, '0b5f0000-0000-4000-8000-000000000a71', NULL, 'synthetic-rule-beta', true, 1.0, 'block', now() - interval '62 minutes');
