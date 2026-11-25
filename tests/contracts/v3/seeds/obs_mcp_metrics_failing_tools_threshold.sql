-- Three synthetic tool metric rows of the case project with distinct call counts.
INSERT INTO tool_metrics (id, project_id, server_name, tool_name, call_count, success_count, failure_count, total_latency_ms, avg_latency_ms, last_called_at, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000c01', 'e209d335-f64b-56a3-8457-1bc9b4b1bd17', 'synthetic-server-alpha', 'synthetic_tool_alpha', 10, 9, 1, 1200.0, 120.0, '2026-11-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5f0000-0000-4000-8000-000000000c02', 'e209d335-f64b-56a3-8457-1bc9b4b1bd17', 'synthetic-server-alpha', 'synthetic_tool_beta', 4, 4, 0, 160.0, 40.0, '2026-11-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5f0000-0000-4000-8000-000000000c03', 'e209d335-f64b-56a3-8457-1bc9b4b1bd17', 'synthetic-server-beta', 'synthetic_tool_gamma', 6, 2, 4, 1800.0, 300.0, '2026-11-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
