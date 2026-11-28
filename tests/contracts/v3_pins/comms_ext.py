"""Case files of the comms_ext family in manifest order, written by the recorder's --pins."""

COMMS_EXT: tuple[str, ...] = (
    "comms_ext_attachment_bad_filename.json",
    "comms_ext_attachment_oversize.json",
    "comms_ext_attachment_delivery_failed.json",
    "comms_ext_send_message_event.json",
    "comms_ext_attachment_event.json",
    "comms_ext_mcp_add_channel_ok.json",
    "comms_ext_mcp_remove_channel_ok.json",
    "comms_ext_mcp_set_channel_project_ok.json",
    "comms_ext_mcp_attach_conversation_ok.json",
    "comms_ext_mcp_detach_conversation_ok.json",
    "comms_ext_mcp_link_identity_ok.json",
    "comms_ext_mcp_resolve_operator_conversation_ok.json",
    "comms_ext_mcp_send_attachment_ok.json",
    "comms_ext_mcp_send_operator_message_ok.json",
    "comms_ext_mcp_send_operator_attachment_ok.json",
    "comms_ext_operator_message_recovery.json",
    "comms_ext_webhook_url_verification.json",
    "comms_ext_webhook_message_received.json",
    "comms_ext_webhook_message_redelivered.json",
    "comms_ext_pipeline_compose_report.json",
)
