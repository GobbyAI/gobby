-- Tasks of the case project.
INSERT INTO tasks (id, project_id, parent_task_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at) VALUES ('478c636c-64d4-5d39-8e72-a188d8b9c176', '06d3955f-57b2-5a87-b6a7-4d7cd9ba9653', NULL, 'Synthetic expansion root', NULL, 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('429e0400-0059-5aba-92c5-fe0d5d3efe0b', '06d3955f-57b2-5a87-b6a7-4d7cd9ba9653', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
-- The case checkout is code-indexed on the recorder machine (an empty index).
INSERT INTO code_indexed_projects (id) VALUES ('06d3955f-57b2-5a87-b6a7-4d7cd9ba9653');
INSERT INTO code_indexed_project_states (machine_id, project_id, root_path, total_files, total_symbols, last_indexed_at, index_duration_ms) SELECT machine_id, project_id, root_path, 0, 0, '2026-01-01T00:00:00Z', 0 FROM project_checkouts WHERE project_id = '06d3955f-57b2-5a87-b6a7-4d7cd9ba9653';
