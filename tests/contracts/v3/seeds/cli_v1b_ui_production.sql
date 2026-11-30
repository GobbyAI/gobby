-- The cli_v1b web UI fixture with the UI enabled in production mode and no exposure recorded.
-- Each row carries the current configuration revision, so the snapshot stays coherent.
DELETE FROM config_store
 WHERE key IN ('ui.enabled', 'ui.mode', 'ui_exposure.mode', 'ui_exposure.port',
               'mcp_exposure.mode', 'mcp_exposure.port');
INSERT INTO config_store (key, value, source, is_secret, revision, updated_at)
SELECT entry.key, entry.value, 'cli-v1b-fixture', FALSE, config_state.revision,
       '2026-01-01 00:00:00+00'
  FROM config_state,
       (VALUES ('ui.enabled', 'true'), ('ui.mode', '"production"')) AS entry (key, value)
 WHERE config_state.id = TRUE;
