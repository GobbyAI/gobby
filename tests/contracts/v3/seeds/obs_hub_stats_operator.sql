-- Two sessions, two tasks and one memory in the case project. The case runs on its own
-- daemon because the tool counts every project's rows.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000c01', 'obs_hub_stats_operator/seeded-active', '21000000-0000-4000-8000-000000000002', 'claude', '53729799-86e6-5283-bd38-c4c65c91a803', 'active', 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5e0000-0000-4000-8000-000000000c02', 'obs_hub_stats_operator/seeded-expired', '21000000-0000-4000-8000-000000000002', 'codex', '53729799-86e6-5283-bd38-c4c65c91a803', 'expired', 2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('0b5e0000-0000-4000-8000-000000000c11', '53729799-86e6-5283-bd38-c4c65c91a803', 'Synthetic hub task one', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'),
  ('0b5e0000-0000-4000-8000-000000000c12', '53729799-86e6-5283-bd38-c4c65c91a803', 'Synthetic hub task two', 2, 'task', 'pending', 'code', 0, 2, '2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO memories (id, project_id, memory_type, content, created_at, updated_at)
VALUES ('0b5e0000-0000-4000-8000-000000000c21', '53729799-86e6-5283-bd38-c4c65c91a803', 'fact', 'Synthetic hub memory', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
