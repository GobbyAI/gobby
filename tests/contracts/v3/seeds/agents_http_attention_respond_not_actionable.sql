-- One open episode that is not actionable.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:7d076229-3b87-5e7a-b739-2c68d728ce72', NULL, NULL, 'f607634f-51a2-5e05-a21c-3d65953d615c', 'blocked', 'synthetic_prompt', 'non_actionable', 'ea3e2190c62b8a5f7edcce516285522884e7b335a11ddd19b9e1cd7e4f996cbe', '{}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
