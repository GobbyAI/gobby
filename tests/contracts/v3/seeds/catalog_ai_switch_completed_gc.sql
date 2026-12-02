-- A completed flip establishes the serving generation before the recorder starts the daemon.
INSERT INTO config_store (key, value, source, is_secret, revision)
SELECT 'ai.embeddings.completed_switch',
       jsonb_build_object(
           'run_id', '1024-cafe4080',
           'committed_revision', state.revision,
           'physical_names', '{"memories":"memories@1024-cafe4080","tool_embeddings":"tool_embeddings@1024-cafe4080"}'::jsonb,
           'old_physical_names', '{"memories":"memories","tool_embeddings":"tool_embeddings@384-old"}'::jsonb,
           'caught_up_watermark', 0,
           'catalog_key', 'qwen3-0.6b-q8',
           'target_dim', 1024,
           'target_model', 'synthetic-switch-model',
           'target_query_prefix', NULL,
           'target_api_base', base.value::jsonb
       )::text,
       'e2e-fixture', false, state.revision
FROM config_state AS state
CROSS JOIN config_store AS base
WHERE state.id AND base.key = 'ai.embeddings.api_base' AND NOT base.is_secret;
