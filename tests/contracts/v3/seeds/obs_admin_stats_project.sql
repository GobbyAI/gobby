-- Fixed-time sessions, tasks, memories and metric events of the case project, all far in
-- the past so the 24-hour counts are zero. The case runs on its own daemon because the
-- metric sections count every project's events.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000101', 'obs_admin_stats_project/seeded-active', '21000000-0000-4000-8000-000000000002', 'claude', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5e0000-0000-4000-8000-000000000102', 'obs_admin_stats_project/seeded-paused', '21000000-0000-4000-8000-000000000002', 'claude', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'paused', 2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5e0000-0000-4000-8000-000000000103', 'obs_admin_stats_project/seeded-expired', '21000000-0000-4000-8000-000000000002', 'codex', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'expired', 3, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000111', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'Synthetic stats task one', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5e0000-0000-4000-8000-000000000112', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'Synthetic stats task two', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO memories (id, project_id, memory_type, content, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000121', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'fact', 'Synthetic stats memory one', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5e0000-0000-4000-8000-000000000122', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'fact', 'Synthetic stats memory two', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO metrics_events (event_type, project_id, name, success, result, created_at)
VALUES
  ('tool_call', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic_tool_alpha', true, 'ok', '2026-01-01T00:00:00Z'),
  ('tool_call', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic_tool_alpha', true, 'ok', '2026-01-01T00:00:01Z'),
  ('tool_call', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic_tool_alpha', true, 'ok', '2026-01-01T00:00:02Z'),
  ('tool_call', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic_tool_beta', true, 'ok', '2026-01-01T00:00:03Z'),
  ('tool_call', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic_tool_beta', true, 'ok', '2026-01-01T00:00:04Z'),
  ('tool_call', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic_tool_gamma', true, 'ok', '2026-01-01T00:00:05Z'),
  ('rule_eval', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic-rule-alpha', true, 'block', '2026-01-01T00:00:06Z'),
  ('rule_eval', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic-rule-alpha', true, 'block', '2026-01-01T00:00:07Z'),
  ('rule_eval', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic-rule-beta', true, 'block', '2026-01-01T00:00:08Z'),
  ('skill_search', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic-skill-alpha', true, 'ok', '2026-01-01T00:00:09Z'),
  ('skill_invoke', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic-skill-alpha', true, 'ok', '2026-01-01T00:00:00Z'),
  ('skill_invoke', '6ece07e7-a1da-55e6-863b-d1cfe18ba3d5', 'synthetic-skill-alpha', true, 'ok', '2026-01-01T00:00:01Z');
