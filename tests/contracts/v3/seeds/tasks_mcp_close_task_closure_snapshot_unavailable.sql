-- A disabled case-project copy of the default definition, which shadows the installed one for this
-- project only, and one open, unclaimed task in the case project. The seeded agent run is seated
-- as default, so no enabled definition seats it, and as a spawned run it is not the operator's
-- own terminal either.
INSERT INTO agent_definitions (id, project_id, name, enabled, enabled_pinned, definition_json, source, created_at, updated_at)
SELECT '7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc9a1', '70624327-ecbd-5318-affc-d4501c2b4ba2', name, FALSE, TRUE, definition_json, 'project', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
FROM agent_definitions WHERE name = 'default' AND project_id IS NULL AND deleted_at IS NULL;
INSERT INTO tasks (id, project_id, title, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES
  ('7a0f3c51-1d2e-4b6a-8c90-5e1f2a3bc911', '70624327-ecbd-5318-affc-d4501c2b4ba2', 'Synthetic unseated close task', 2, 'task', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
