-- Synthetic rows of one case, with fixed ids.
INSERT INTO workspaces (id, machine_id, ref, name, created_at, updated_at)
VALUES ('8834a435-7bb4-5368-9955-7d6431e2b790', '21000000-0000-4000-8000-000000000002', 1005, 'gap-1005', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('187ecf4e-9672-5001-a76e-14f2dad14e05', 'native', 'gobby', 'live', 'synthetic-spawn-187ecf4e-9672-5001-a76e-14f2dad14e05', '21000000-0000-4000-8000-000000000002', '{"host_terminal_id": "synthetic-host-187ecf4e-9672-5001-a76e-14f2dad14e05"}', 'synthetic-host-187ecf4e-9672-5001-a76e-14f2dad14e05', 'synthetic-stale-epoch', NULL, 24, 80, 'c3a8718d-091d-5062-a068-477b987768dc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator, locator_key, host_epoch, title, rows, cols, project_id, attempt_started_at, created_at, updated_at)
VALUES ('284f8d44-2150-50cc-8075-a27a77dc8d08', 'native', 'gobby', 'exited', 'synthetic-spawn-284f8d44-2150-50cc-8075-a27a77dc8d08', '21000000-0000-4000-8000-000000000002', NULL, NULL, NULL, NULL, 24, 80, 'c3a8718d-091d-5062-a068-477b987768dc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_tabs (id, workspace_id, ref, title, project_id, position, layout, created_at, updated_at)
VALUES ('245796a4-0ede-5295-bfc7-6ebeeeb1e28b', '8834a435-7bb4-5368-9955-7d6431e2b790', 0, 'tab-0', 'c3a8718d-091d-5062-a068-477b987768dc', 0, '{"kind": "split", "axis": "horizontal", "ratio": 0.5, "children": [{"kind": "pane", "pane_id": "ad28366f-47db-5d20-aff3-0dcc8b1b1fd2"}, {"kind": "pane", "pane_id": "3b2cae59-78a9-5f81-a39f-e7fb7fac28e9"}]}', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('ad28366f-47db-5d20-aff3-0dcc8b1b1fd2', '245796a4-0ede-5295-bfc7-6ebeeeb1e28b', 0, '187ecf4e-9672-5001-a76e-14f2dad14e05', false, 'p0', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO workspace_panes (id, tab_id, ref, terminal_id, owns_terminal, label, created_at, updated_at)
VALUES ('3b2cae59-78a9-5f81-a39f-e7fb7fac28e9', '245796a4-0ede-5295-bfc7-6ebeeeb1e28b', 1, '284f8d44-2150-50cc-8075-a27a77dc8d08', true, 'p1', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
