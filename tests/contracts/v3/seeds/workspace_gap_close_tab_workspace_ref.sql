-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('152f6898-887d-5ce1-baf5-a14fe353a9d5', '21000000-0000-4000-8000-000000000002', 1014, 'gap-1014', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('33566198-18d4-58bb-9e2e-c52208f4607e', 'native', 'gobby', 'live', 'synthetic-spawn-33566198-18d4-58bb-9e2e-c52208f4607e', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-33566198-18d4-58bb-9e2e-c52208f4607e"}', 'synthetic-host-33566198-18d4-58bb-9e2e-c52208f4607e', 'synthetic-stale-epoch', NULL, 24, 80, 'b60156c4-9575-5bb7-83e5-b6735f6d31bb', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('43b06066-4d8c-5f8c-856e-02bf9b0b2d42', '152f6898-887d-5ce1-baf5-a14fe353a9d5', 0, 'tab-0', 'b60156c4-9575-5bb7-83e5-b6735f6d31bb', 0, '{"kind": "pane", "pane_id": "a874a0f2-e2aa-5ee6-b846-00745b1dd32a"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('a874a0f2-e2aa-5ee6-b846-00745b1dd32a', '43b06066-4d8c-5f8c-856e-02bf9b0b2d42', 0, '33566198-18d4-58bb-9e2e-c52208f4607e', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
