-- Tasks of the case project.
INSERT INTO tasks (id, project_id, parent_task_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at) VALUES ('389691a8-2a38-5c21-becd-758543758add', '22922e4a-8c9c-5283-9c51-685a8b5b0a2d', NULL, 'Synthetic expansion root', NULL, 2, 'epic', 'pending', 'code', 0, 1, '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
-- Registered plan rows of the case project.
INSERT INTO plans (id, project_id, plan_id, plan_path, plan_hash, plan_kind, state, root_task_ref, created_at, updated_at, archived_at) VALUES ('e394c919-78a9-58e2-9df5-1031f5d56ceb', '22922e4a-8c9c-5283-9c51-685a8b5b0a2d', 'task-1-synthetic', '.gobby/plans/task-1-synthetic.md', '0000000000000000000000000000000000000000000000000000000000000000', 'implementation', 'active', '1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', NULL);
-- The case checkout has an empty code index.
INSERT INTO code_indexed_projects (id) VALUES ('22922e4a-8c9c-5283-9c51-685a8b5b0a2d');
INSERT INTO code_indexed_project_states (machine_id, project_id, root_path, total_files, total_symbols, last_indexed_at, index_duration_ms) SELECT machine_id, project_id, root_path, 0, 0, '2026-01-01T00:00:00Z', 0 FROM project_checkouts WHERE project_id = '22922e4a-8c9c-5283-9c51-685a8b5b0a2d';
