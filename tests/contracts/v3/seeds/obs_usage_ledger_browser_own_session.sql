-- One token event of the holder's own session, read by the holder's browser cookie.
INSERT INTO token_events (session_id, project_id, message_id, source, origin, model, input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens, api_calls, event_at)
SELECT id, project_id, 'obs_usage_ledger_browser_own_session-m1', 'claude', 'transcript', 'synthetic-model-alpha', 8, 2, 0, 0, 1, '2026-11-20T09:00:00Z'
  FROM sessions
 WHERE external_id = 'obs_usage_ledger_browser_own_session/holder';
