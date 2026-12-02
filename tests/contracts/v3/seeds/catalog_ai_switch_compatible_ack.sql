-- A second serving daemon has acknowledged this exact generation and revision.
INSERT INTO embedding_generation_acks (
    daemon_instance_id, generation, committed_revision, acknowledged, lease_expires_at
)
SELECT 'f870adf2-4adc-56af-a704-9b0df21bdcf5',
       value::jsonb ->> 'run_id',
       (value::jsonb ->> 'committed_revision')::bigint,
       true,
       CURRENT_TIMESTAMP + INTERVAL '2 minutes'
FROM config_store
WHERE key = 'ai.embeddings.completed_switch';
