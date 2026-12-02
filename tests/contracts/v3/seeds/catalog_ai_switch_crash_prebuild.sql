-- The phase starts at staging and its deterministic run ID names both target collections.
INSERT INTO config_store (key, value, source, is_secret, revision)
SELECT 'ai.embeddings.switch_run',
       jsonb_build_object(
           'run_id', '1024-cafe4080',
           'catalog_key', 'qwen3-0.6b-q8',
           'target_dim', 1024,
           'target_model', 'synthetic-switch-model',
           'target_query_prefix', E'Instruct: Given a search query, retrieve relevant passages that answer the query\nQuery: ',
           'target_api_base', value::jsonb,
           'provider', 'vllm',
           'phase', 'staging',
           'old_catalog_id', NULL,
           'old_dim', 384,
           'old_physical_names', '{}'::jsonb,
           'physical_names', '{}'::jsonb,
           'caught_up_watermark', 0,
           'error', NULL,
           'started_at', '2026-01-01T00:00:00+00:00',
           'updated_at', '2026-01-01T00:00:00+00:00'
       )::text,
       'e2e-fixture', false, revision
FROM config_store
WHERE key = 'ai.embeddings.api_base' AND NOT is_secret;
