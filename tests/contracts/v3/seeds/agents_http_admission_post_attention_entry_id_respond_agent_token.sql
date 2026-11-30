-- Pin the runner principal: a seq_num past the seeded rows, and fixed timestamps no
-- expiry sweep reaches, so its credential's session stays live.
UPDATE sessions SET seq_num = 900, created_at = '2100-01-01T00:00:00+00:00', updated_at = '2100-01-01T00:00:00+00:00', last_activity = '2100-01-01T00:00:00+00:00' WHERE id = '5db3bef1-e6c8-5f97-9efd-393fa760cf38';
-- One open actionable episode offering options 1 and 2.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:737e0f10-8f09-576d-99d9-8d0b5c60dd57', NULL, NULL, 'e0c9653a-7fb5-5766-b2da-26a74b5f311d', 'blocked', 'synthetic_prompt', 'actionable', '51f9d19f6947e37b577f0660feb45835a3fada44e8c3574cb503baf3e7c04f16', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
