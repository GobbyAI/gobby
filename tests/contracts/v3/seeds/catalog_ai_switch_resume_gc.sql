-- Resume GC after the flip's durable commit cleared its original journal.
INSERT INTO config_store (key, value, source, is_secret, revision)
SELECT 'ai.embeddings.switch_run',
       (
           value::jsonb - 'committed_revision' || jsonb_build_object(
               'provider', 'vllm',
               'phase', 'gc',
               'started_at', '2026-01-01T00:00:00+00:00',
               'updated_at', '2026-01-01T00:00:00+00:00'
           )
       )::text,
       'e2e-fixture', false, revision
FROM config_store
WHERE key = 'ai.embeddings.completed_switch';
