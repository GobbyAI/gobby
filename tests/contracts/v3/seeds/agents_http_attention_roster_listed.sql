-- One live session holding a task claim, with an open actionable episode and no
-- terminal (the roster lists a session with no terminal only while it holds a
-- claim), on a daemon of its own; its times are pinned to 2100-01-01 so no
-- expiry sweep reaches it.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
VALUES ('9904b7fc-f906-55b3-8f3f-58465fd57f5a', 'agents_http_attention_roster_listed/parent', '21000000-0000-4000-8000-000000000002', 'claude', 'e5b86130-2457-5765-b0ca-50af2719770b', 'active', 1, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
INSERT INTO tasks (id, project_id, title, description, priority, task_type, review_status, category, review_fail_count, seq_num, path_cache, created_at, updated_at)
VALUES ('d135cce6-c8fc-5872-8d05-e881f24db49f', 'e5b86130-2457-5765-b0ca-50af2719770b', 'Synthetic spawn task', 'Synthetic description.', 2, 'task', 'pending', 'code', 0, 1, '1', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00');
UPDATE tasks SET claimed_by_session_id = '9904b7fc-f906-55b3-8f3f-58465fd57f5a' WHERE id = 'd135cce6-c8fc-5872-8d05-e881f24db49f';
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:9904b7fc-f906-55b3-8f3f-58465fd57f5a', NULL, '9904b7fc-f906-55b3-8f3f-58465fd57f5a', 'e0378a82-06c9-5e0f-b3f6-fb8cb93aca2c', 'blocked', 'synthetic_prompt', 'actionable', 'da174ffcf09af04964c4a5586767cb056078b7053bc4ec1ef85d47e6be91c6f2', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
