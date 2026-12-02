-- A synthetic persisted switch journal with no active background task.
INSERT INTO config_store (key, value, source, is_secret, revision)
VALUES ('ai.embeddings.switch_run', '{"run_id":"2048-1a2b3c4d","catalog_key":"qwen3-0.6b-q8","target_dim":2048,"target_model":"synthetic-switch-model","target_query_prefix":null,"target_api_base":null,"provider":"openai-compatible","phase":"flipping","started_at":"2026-01-01T00:00:00+00:00","updated_at":"2026-01-01T00:00:00+00:00","error":"Synthetic alias refusal."}', 'e2e-fixture', false, 0);
