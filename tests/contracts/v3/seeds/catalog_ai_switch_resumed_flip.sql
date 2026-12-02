-- The daemon has already repointed both aliases, but the flip transaction was interrupted.
INSERT INTO config_store (key, value, source, is_secret, revision)
SELECT 'ai.embeddings.switch_run',
       jsonb_build_object(
           'run_id', '1024-cafe4080',
           'catalog_key', 'qwen3-0.6b-q8',
           'target_dim', 1024,
           'target_model', 'synthetic-switch-model',
           'target_query_prefix', NULL,
           'target_api_base', value::jsonb,
           'provider', 'vllm',
           'phase', 'flipping',
           'started_at', '2026-01-01T00:00:00+00:00',
           'updated_at', '2026-01-01T00:00:00+00:00',
           'old_physical_names', '{"memories":"memories","tool_embeddings":"tool_embeddings"}'::jsonb,
           'physical_names', '{"memories":"memories@1024-cafe4080","tool_embeddings":"tool_embeddings@1024-cafe4080"}'::jsonb
       )::text,
       'e2e-fixture', false, 0
FROM config_store
WHERE key = 'ai.embeddings.api_base' AND NOT is_secret;
