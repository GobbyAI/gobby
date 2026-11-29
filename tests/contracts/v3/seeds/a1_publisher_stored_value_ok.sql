-- Pre-start state for a1_publisher_stored_value_ok: a stored valid value the first boot publishes.
UPDATE config_state SET revision = GREATEST(revision, 0) WHERE id = TRUE;
INSERT INTO config_store (key, value, source, is_secret, revision) VALUES
('code_index.symbol_summary.batch_size', '21', 'e2e-fixture', false, 0)
ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, source = EXCLUDED.source,
    is_secret = EXCLUDED.is_secret, revision = EXCLUDED.revision;
