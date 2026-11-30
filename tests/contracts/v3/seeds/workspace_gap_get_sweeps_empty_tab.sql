-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('3adc55c4-6e17-5757-9db9-b0e705dd6122', '21000000-0000-4000-8000-000000000002', 1006, 'gap-1006', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('258e54eb-81a3-517f-8802-9fd17030304c', 'native', 'gobby', 'live', 'synthetic-spawn-258e54eb-81a3-517f-8802-9fd17030304c', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-258e54eb-81a3-517f-8802-9fd17030304c"}', 'synthetic-host-258e54eb-81a3-517f-8802-9fd17030304c', 'synthetic-stale-epoch', NULL, 24, 80, '8bd3b85d-c4ee-5da1-a7a7-6c08409094e1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('fc0fe363-1776-5d18-af25-0be9c4fbce0e', '3adc55c4-6e17-5757-9db9-b0e705dd6122', 0, 'tab-0', '8bd3b85d-c4ee-5da1-a7a7-6c08409094e1', 0, '{"kind": "pane", "pane_id": "fa904cd4-3dd6-536d-abbb-8627710202a9"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('fa904cd4-3dd6-536d-abbb-8627710202a9', 'fc0fe363-1776-5d18-af25-0be9c4fbce0e', 0, '258e54eb-81a3-517f-8802-9fd17030304c', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('27f3bba9-3e99-5324-897d-5de7670819ea', 'native', 'gobby', 'exited', 'synthetic-spawn-27f3bba9-3e99-5324-897d-5de7670819ea', '21000000-0000-4000-8000-000000000002', NULL, NULL, NULL, NULL, 24, 80, '8bd3b85d-c4ee-5da1-a7a7-6c08409094e1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('009190a1-983e-56cf-ade7-75e7f08ccc28', '3adc55c4-6e17-5757-9db9-b0e705dd6122', 1, 'tab-1', '8bd3b85d-c4ee-5da1-a7a7-6c08409094e1', 1, '{"kind": "pane", "pane_id": "8bf24ffb-6a97-578a-9230-d31ca22ea407"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('8bf24ffb-6a97-578a-9230-d31ca22ea407', '009190a1-983e-56cf-ade7-75e7f08ccc28', 0, '27f3bba9-3e99-5324-897d-5de7670819ea', true, 'p1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
