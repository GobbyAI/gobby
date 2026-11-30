-- Pin the caller principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = 'f669f1fb-4373-5c93-809f-95ecbc2e3616';
-- One local terminal session, which is not an ACP session.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '76af78dc-a7c7-54ab-a6a7-a0995dbaa2ba', 'sessions_http_admission_post_sessions_session_id_acp_delete_managed_cookie/subject', '21000000-0000-4000-8000-000000000002', 'claude', 'f8117489-2acf-5a28-bcae-850d0b3a93d8', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
