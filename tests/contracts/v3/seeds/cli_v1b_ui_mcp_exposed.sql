-- The cli_v1b web UI fixture with a recorded tailnet /mcp exposure on port 443 and the UI at its
-- defaults. Each row carries the current configuration revision, so the snapshot stays coherent.
DELETE FROM config_store
 WHERE key IN ('ui.enabled', 'ui.mode', 'ui_exposure.mode', 'ui_exposure.port',
               'mcp_exposure.mode', 'mcp_exposure.port');
INSERT INTO config_store (key, value, source, is_secret, revision, updated_at)
SELECT entry.key, entry.value, 'cli-v1b-fixture', FALSE, config_state.revision,
       '2026-01-01 00:00:00+00'
  FROM config_state,
       (VALUES ('mcp_exposure.mode', '"tailnet"'), ('mcp_exposure.port', '443')) AS entry (key, value)
 WHERE config_state.id = TRUE;
