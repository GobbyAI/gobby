-- Pre-start state for a1_publisher_stored_revision_ok: a stored value at a later revision.
UPDATE config_state SET revision = GREATEST(revision, 4) WHERE id = TRUE;
INSERT INTO config_store (key, value, source, is_secret, revision) VALUES
('code_index.nightly_repair_enabled', 'false', 'e2e-fixture', false, 4)
ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, source = EXCLUDED.source,
    is_secret = EXCLUDED.is_secret, revision = EXCLUDED.revision;
