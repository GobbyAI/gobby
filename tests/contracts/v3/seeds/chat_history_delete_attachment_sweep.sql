-- One message of the swept conversation, an attachment bound to the conversation and one bound
-- to that message, both in the case project. Their bytes are the family startup's
-- files_home_files, at the locator the sweep rebuilds from project id, attachment id and file name.
INSERT INTO chat_messages (id, conversation_id, role, content, seq, created_at)
VALUES ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1301', 'corpus-chat-sweep', 'user', 'corpus sweep line', 1, '2026-01-01T00:00:01Z');
INSERT INTO chat_attachments (id, machine_id, project_id, draft_id, conversation_id, message_id, filename, mime_type, size_bytes, local_path, published)
VALUES
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a2001', '21000000-0000-4000-8000-000000000002', '6b7d25ba-e974-5682-8351-d09742fdb091', NULL, 'corpus-chat-sweep', NULL, 'corpus-note.txt', 'text/plain', 21, '_personal/attachments/6b7d25ba-e974-5682-8351-d09742fdb091/c4/c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a2001/corpus-note.txt', true),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a2002', '21000000-0000-4000-8000-000000000002', '6b7d25ba-e974-5682-8351-d09742fdb091', NULL, NULL, 'c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1301', 'corpus-bound.txt', 'text/plain', 21, '_personal/attachments/6b7d25ba-e974-5682-8351-d09742fdb091/c4/c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a2002/corpus-bound.txt', true);
