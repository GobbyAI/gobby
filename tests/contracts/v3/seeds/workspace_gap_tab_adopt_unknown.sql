-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('38df0e83-89fb-5d19-864b-671abf058b91', '21000000-0000-4000-8000-000000000002', 1012, 'gap-1012', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('3791094f-f6c6-56c6-9dae-9faa5316d961', 'native', 'gobby', 'live', 'synthetic-spawn-3791094f-f6c6-56c6-9dae-9faa5316d961', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-3791094f-f6c6-56c6-9dae-9faa5316d961"}', 'synthetic-host-3791094f-f6c6-56c6-9dae-9faa5316d961', 'synthetic-stale-epoch', NULL, 24, 80, '2f99d435-8a9f-5192-a769-a7bb25c87e7f', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('a9d0591d-4f1f-566d-b318-be8ed4ff5f8c', '38df0e83-89fb-5d19-864b-671abf058b91', 0, 'tab-0', '2f99d435-8a9f-5192-a769-a7bb25c87e7f', 0, '{"kind": "pane", "pane_id": "84300c2b-6f38-5326-a0fb-85347cb2294c"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('84300c2b-6f38-5326-a0fb-85347cb2294c', 'a9d0591d-4f1f-566d-b318-be8ed4ff5f8c', 0, '3791094f-f6c6-56c6-9dae-9faa5316d961', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
