-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('043bee67-75a1-58fe-ae79-2114383a7284', '21000000-0000-4000-8000-000000000002', 1027, 'gap-1027', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('438ca65d-2eaa-53b9-900d-4de89c9abead', 'native', 'gobby', 'live', 'synthetic-spawn-438ca65d-2eaa-53b9-900d-4de89c9abead', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-438ca65d-2eaa-53b9-900d-4de89c9abead"}', 'synthetic-host-438ca65d-2eaa-53b9-900d-4de89c9abead', 'synthetic-stale-epoch', NULL, 24, 80, 'e4ce5c28-1a78-5818-9c40-e18e7694f7a6', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('db55bd14-a2e6-5407-aa43-3f9d15b0a957', '043bee67-75a1-58fe-ae79-2114383a7284', 0, 'tab-0', 'e4ce5c28-1a78-5818-9c40-e18e7694f7a6', 0, '{"kind": "pane", "pane_id": "a8ccb1d4-8900-508b-a0ac-2cd0b4fc452a"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('a8ccb1d4-8900-508b-a0ac-2cd0b4fc452a', 'db55bd14-a2e6-5407-aa43-3f9d15b0a957', 0, '438ca65d-2eaa-53b9-900d-4de89c9abead', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
