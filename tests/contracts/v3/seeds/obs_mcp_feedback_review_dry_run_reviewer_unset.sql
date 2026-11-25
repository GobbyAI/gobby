-- One unreviewed feedback row of a session in the case project, and a synthetic global prompt template at the configured prompt path, so the
-- batch is frozen, the prompt renders, and the launch of the unconfigured reviewer
-- fails the run.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, created_at, updated_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000e01', 'obs_mcp_feedback_review_dry_run_reviewer_unset/seeded', '21000000-0000-4000-8000-000000000002', 'claude', 'fef825af-2e16-5c89-99e4-715d41e5db51', 'active', 7, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')
ON CONFLICT (id) DO NOTHING;
INSERT INTO session_feedback (id, session_id, source, kind, evidence, impact, frequency, reviewed, created_at)
VALUES
  ('0b5f0000-0000-4000-8000-000000000e11', '0b5f0000-0000-4000-8000-000000000e01', 'survey', 'friction', 'synthetic evidence e11', 'synthetic impact', 'repeated', false, '2026-08-01T12:00:00+00:00');
INSERT INTO prompts (id, name, description, content, version, scope, project_id, enabled)
VALUES ('0b5f0000-0000-4000-8000-000000000e21', 'feedback/review', 'synthetic prompt', 'Synthetic prompt.', '1.0.0', 'global', NULL, true);
