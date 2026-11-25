-- Three synthetic tool metric rows of the case project with distinct call counts.
-- The caller's session in the case project gives the call its project.
INSERT INTO tool_metrics (id, project_id, server_name, tool_name, call_count, success_count, failure_count, total_latency_ms, avg_latency_ms, last_called_at, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000e01', 'e9998e5f-9086-5dbe-920a-c346372a3963', 'synthetic-server-alpha', 'synthetic_tool_alpha', 10, 9, 1, 1200.0, 120.0, '2026-11-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5f0000-0000-4000-8000-000000000e02', 'e9998e5f-9086-5dbe-920a-c346372a3963', 'synthetic-server-alpha', 'synthetic_tool_beta', 4, 4, 0, 160.0, 40.0, '2026-11-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5f0000-0000-4000-8000-000000000e03', 'e9998e5f-9086-5dbe-920a-c346372a3963', 'synthetic-server-beta', 'synthetic_tool_gamma', 6, 2, 4, 1800.0, 300.0, '2026-11-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
