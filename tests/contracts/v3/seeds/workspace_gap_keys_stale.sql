-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('ece79287-63cc-5711-8719-d3c6bd4a07c8', '21000000-0000-4000-8000-000000000002', 1032, 'gap-1032', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('aa75657c-b6ba-5d01-a9b7-5cf499782a9c', 'native', 'gobby', 'live', 'synthetic-spawn-aa75657c-b6ba-5d01-a9b7-5cf499782a9c', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-aa75657c-b6ba-5d01-a9b7-5cf499782a9c"}', 'synthetic-host-aa75657c-b6ba-5d01-a9b7-5cf499782a9c', 'synthetic-stale-epoch', NULL, 24, 80, '4380d1bc-3a06-576b-ae1d-08ee9de02dda', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('ebe40602-1cf8-55dc-98a2-83f53ca67f4d', 'ece79287-63cc-5711-8719-d3c6bd4a07c8', 0, 'tab-0', '4380d1bc-3a06-576b-ae1d-08ee9de02dda', 0, '{"kind": "pane", "pane_id": "33ec0566-ff12-5985-908d-ecdc779d699c"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('33ec0566-ff12-5985-908d-ecdc779d699c', 'ebe40602-1cf8-55dc-98a2-83f53ca67f4d', 0, 'aa75657c-b6ba-5d01-a9b7-5cf499782a9c', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
