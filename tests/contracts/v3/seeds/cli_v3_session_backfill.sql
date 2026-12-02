UPDATE sessions
SET context_window = 1000, context_used_tokens = 500, context_usage_ratio = 0.5
WHERE id = 'a3110000-0000-4000-8000-000000000001';
