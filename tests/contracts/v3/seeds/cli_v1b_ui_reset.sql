-- The cli_v1b web UI fixture at its defaults: the UI is disabled and neither the Web UI nor /mcp
-- exposure is recorded, so each ui case starts from the same configuration.
DELETE FROM config_store
 WHERE key IN ('ui.enabled', 'ui.mode', 'ui_exposure.mode', 'ui_exposure.port',
               'mcp_exposure.mode', 'mcp_exposure.port');
