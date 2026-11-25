-- Three synthetic tool metric rows of the case project last called long ago, and one
-- called an hour ago. The case runs on its own daemon because cleanup reads every
-- project's rows.
INSERT INTO tool_metrics (id, project_id, server_name, tool_name, call_count, success_count, failure_count, total_latency_ms, avg_latency_ms, last_called_at, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-00000000a201', 'ac69a395-6e79-5d8e-bbd8-e3d3dced57b2', 'synthetic-server-alpha', 'synthetic_tool_alpha', 10, 9, 1, 1200.0, 120.0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5f0000-0000-4000-8000-00000000a202', 'ac69a395-6e79-5d8e-bbd8-e3d3dced57b2', 'synthetic-server-alpha', 'synthetic_tool_beta', 4, 4, 0, 160.0, 40.0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5f0000-0000-4000-8000-00000000a203', 'ac69a395-6e79-5d8e-bbd8-e3d3dced57b2', 'synthetic-server-beta', 'synthetic_tool_gamma', 6, 2, 4, 1800.0, 300.0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO tool_metrics (id, project_id, server_name, tool_name, call_count, success_count, failure_count, total_latency_ms, avg_latency_ms, last_called_at, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000a29', 'ac69a395-6e79-5d8e-bbd8-e3d3dced57b2', 'synthetic-server-beta', 'synthetic_tool_recent', 2, 2, 0, 20.0, 10.0, now() - interval '1 hour', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
