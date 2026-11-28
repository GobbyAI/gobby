-- Pre-start state for a1_publisher_restart_key_ok: a stored restart-scoped key read at start.
UPDATE config_state SET revision = GREATEST(revision, 0) WHERE id = TRUE;
INSERT INTO config_store (key, value, source, is_secret, revision) VALUES
('code_index.symbol_summary.max_concurrency', '3', 'e2e-fixture', false, 0)
ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, source = EXCLUDED.source,
    is_secret = EXCLUDED.is_secret, revision = EXCLUDED.revision;
