-- One unreviewed feedback row of a session in the case project. The recording daemon starts outside a source checkout, so its startup syncs no
-- bundled prompt template; the batch is frozen and then finalized as failed when
-- the prompt does not load.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000e01', 'obs_mcp_feedback_review_dry_run_prompt_missing/seeded', '21000000-0000-4000-8000-000000000002', 'claude', 'c7689ad2-6a71-50d1-83f5-b3dddd3c17a6', 'active', 7, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
INSERT INTO session_feedback (id, session_id, source, kind, evidence, impact, frequency, reviewed, created_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000e11', '0b5f0000-0000-4000-8000-000000000e01', 'survey', 'friction', 'synthetic evidence e11', 'synthetic impact', 'repeated', false, '2026-08-01T12:00:00+00:00');
