-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('194cca78-abd2-59bf-a725-17bb4e5f8a60', '21000000-0000-4000-8000-000000000002', 1004, 'gap-1004', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('b206b212-3488-50a5-845c-55f04257db18', 'native', 'gobby', 'live', 'synthetic-spawn-b206b212-3488-50a5-845c-55f04257db18', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-b206b212-3488-50a5-845c-55f04257db18"}', 'synthetic-host-b206b212-3488-50a5-845c-55f04257db18', 'synthetic-stale-epoch', NULL, 24, 80, '4b8603c8-b9f5-5b68-a87e-52bea52d3ca2', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('4b0cb35d-be7d-595a-b6ff-196396a54c03', '194cca78-abd2-59bf-a725-17bb4e5f8a60', 0, 'tab-0', '4b8603c8-b9f5-5b68-a87e-52bea52d3ca2', 0, '{"kind": "split", "axis": "horizontal", "ratio": 0.5, "children": [{"kind": "pane", "pane_id": "b0c2dc24-aa14-5511-bba4-d97e345387c6"}, {"kind": "pane", "pane_id": "f337c5ca-04a4-55c6-bf3a-e7e5cda3f24e"}]}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('b0c2dc24-aa14-5511-bba4-d97e345387c6', '4b0cb35d-be7d-595a-b6ff-196396a54c03', 0, 'b206b212-3488-50a5-845c-55f04257db18', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('f337c5ca-04a4-55c6-bf3a-e7e5cda3f24e', '4b0cb35d-be7d-595a-b6ff-196396a54c03', 1, NULL, true, 'p1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
