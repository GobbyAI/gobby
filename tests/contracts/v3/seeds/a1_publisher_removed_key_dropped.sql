-- Pre-start state for a1_publisher_removed_key_dropped: a stored row for a key of the declared removed-fields set, which the first boot drops.
UPDATE config_state SET revision = GREATEST(revision, 0) WHERE id = TRUE;
INSERT INTO config_store (key, value, source, is_secret, revision) VALUES
('code_index.community_label.decisions_model', '"synthetic-model"', 'e2e-fixture', false, 0)
ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, source = EXCLUDED.source,
    is_secret = EXCLUDED.is_secret, revision = EXCLUDED.revision;
