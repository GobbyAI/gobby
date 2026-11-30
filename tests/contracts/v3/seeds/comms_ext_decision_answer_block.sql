-- The allowed Telegram sender's identity, bound to the asking comms session, with its DM as the
-- conversation the session's outbound messages go to.
INSERT INTO comms_identities (id, channel_id, external_user_id, external_username, session_id, project_id, metadata_json)
VALUES ('c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0501', '5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0002', '700001', 'corpus_asker', 'd362ea9a-7afe-5a19-b847-ed94ff6aeef0', NULL, '{"telegram_dm_conversation_id": "700001", "conversation_reference": {"conversation_id": "700001"}}');
