-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('bd7f3c83-a1ab-5ef3-b6d9-fed05cb1cd56', '21000000-0000-4000-8000-000000000002', 1016, 'gap-1016', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('e14266f7-dab1-50e8-9a36-48798ccc5fbc', 'native', 'gobby', 'live', 'synthetic-spawn-e14266f7-dab1-50e8-9a36-48798ccc5fbc', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-e14266f7-dab1-50e8-9a36-48798ccc5fbc"}', 'synthetic-host-e14266f7-dab1-50e8-9a36-48798ccc5fbc', 'synthetic-stale-epoch', NULL, 24, 80, '13e6126c-79e5-5fae-b1f1-b32a6304be7f', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('572581e0-f23b-54ea-a818-6a27f149148c', 'bd7f3c83-a1ab-5ef3-b6d9-fed05cb1cd56', 0, 'tab-0', '13e6126c-79e5-5fae-b1f1-b32a6304be7f', 0, '{"kind": "pane", "pane_id": "300be3b7-b564-5c1d-923f-36197c41e2c0"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('300be3b7-b564-5c1d-923f-36197c41e2c0', '572581e0-f23b-54ea-a818-6a27f149148c', 0, 'e14266f7-dab1-50e8-9a36-48798ccc5fbc', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('035ea3c2-f548-542a-82df-6f0a330bfbe1', 'native', 'gobby', 'live', 'synthetic-spawn-035ea3c2-f548-542a-82df-6f0a330bfbe1', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-035ea3c2-f548-542a-82df-6f0a330bfbe1"}', 'synthetic-host-035ea3c2-f548-542a-82df-6f0a330bfbe1', 'synthetic-stale-epoch', NULL, 24, 80, '13e6126c-79e5-5fae-b1f1-b32a6304be7f', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('d406fb27-2bc9-5eee-a9d7-e1869c88e555', 'bd7f3c83-a1ab-5ef3-b6d9-fed05cb1cd56', 1, 'tab-1', '13e6126c-79e5-5fae-b1f1-b32a6304be7f', 1, '{"kind": "pane", "pane_id": "7d34209b-7ab2-5568-800e-1380676940a3"}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('7d34209b-7ab2-5568-800e-1380676940a3', 'd406fb27-2bc9-5eee-a9d7-e1869c88e555', 0, '035ea3c2-f548-542a-82df-6f0a330bfbe1', false, 'p1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
