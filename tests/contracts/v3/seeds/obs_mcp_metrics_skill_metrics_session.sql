-- One search and two invocations of a synthetic skill for one fixed session id, an hour
-- inside the window.
INSERT INTO metrics_events (event_type, project_id, session_id, server_name, name, success, latency_ms, result, created_at)
VALUES
  ('skill_search', NULL, '0b5f0000-0000-4000-8000-000000000a81', NULL, 'synthetic-skill-alpha', true, 3.0, NULL, now() - interval '60 minutes'),
  ('skill_invoke', NULL, '0b5f0000-0000-4000-8000-000000000a81', NULL, 'synthetic-skill-alpha', true, 5.0, NULL, now() - interval '61 minutes'),
  ('skill_invoke', NULL, '0b5f0000-0000-4000-8000-000000000a81', NULL, 'synthetic-skill-alpha', true, 7.0, NULL, now() - interval '62 minutes');
