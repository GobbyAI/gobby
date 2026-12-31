use sha2::{Digest, Sha256};

pub const RUNNER_PROTOCOL_VERSION: u32 = 1;
pub const BASELINE_VERSION: i32 = 420;
pub const BASELINE_CHECKSUM: &str =
    "e5b08e67d3f5df97cfac96b9b12aac1f4f936a9465220f27b95d6e067e207e3a";
pub const BASELINE_SQL: &str = include_str!("../../assets/schema/baseline.sql");
pub const SEED_MANIFEST_JSON: &str = include_str!("../../assets/schema/seed.manifest.json");
pub const CATALOG_MANIFEST_JSON: &str = include_str!("../../assets/schema/catalog.manifest.json");

/// Receipt filename of the embedded baseline (`baseline@<BASELINE_VERSION>`).
pub(crate) fn baseline_filename() -> String {
    format!("baseline@{BASELINE_VERSION}")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct EmbeddedMigration {
    pub version: i32,
    pub filename: &'static str,
    pub checksum: &'static str,
    pub sql: &'static str,
}

pub(crate) const MIGRATIONS: &[EmbeddedMigration] = &[
    EmbeddedMigration {
        version: 421,
        filename: "421_drop_provider_model_routes.sql",
        checksum: "d3de405d14b6e2d1096f928b905b781c3d4813c764038eb7d4f2e926943f3d90",
        sql: include_str!("../../assets/schema/migrations/421_drop_provider_model_routes.sql"),
    },
    EmbeddedMigration {
        version: 422,
        filename: "422_restore_public_privilege_revokes.sql",
        checksum: "778e4101727b179ffa16a7a51eaa513ed6c52422b62eceb786c150900b2c19ef",
        sql: include_str!(
            "../../assets/schema/migrations/422_restore_public_privilege_revokes.sql"
        ),
    },
    EmbeddedMigration {
        version: 423,
        filename: "423_add_session_handoffs.sql",
        checksum: "fedc1a62b0a5cda9c104c99fc640ac7a8b36c27c65f5d10491541cef429f8cd5",
        sql: include_str!("../../assets/schema/migrations/423_add_session_handoffs.sql"),
    },
    EmbeddedMigration {
        version: 424,
        filename: "424_add_close_review_fingerprint_components.sql",
        checksum: "4ce4e7aeb50cb820173c42fb561c343ca9c80cfeb33ed228b1ba9504e8f2cd33",
        sql: include_str!(
            "../../assets/schema/migrations/424_add_close_review_fingerprint_components.sql"
        ),
    },
    EmbeddedMigration {
        version: 425,
        filename: "425_add_external_pending_close_review_status.sql",
        checksum: "d5bf7a2f1cbe660a2ff50751b79d302f16963e0452c7ae9b6a47718d657b7d1f",
        sql: include_str!(
            "../../assets/schema/migrations/425_add_external_pending_close_review_status.sql"
        ),
    },
    EmbeddedMigration {
        version: 426,
        filename: "426_retire_legacy_wiki.sql",
        checksum: "b390c1b8350fa4ec28fa40204db6ae8fbc25f4ad622595dd06e1b3ef64a5b7f4",
        sql: include_str!("../../assets/schema/migrations/426_retire_legacy_wiki.sql"),
    },
    EmbeddedMigration {
        version: 427,
        filename: "427_remove_session_summary_revisions.sql",
        checksum: "a766908d0dbfac143765e98530a8dd16b25b4060a2b9039d31c309269fb9b140",
        sql: include_str!(
            "../../assets/schema/migrations/427_remove_session_summary_revisions.sql"
        ),
    },
    EmbeddedMigration {
        version: 428,
        filename: "428_add_agent_end_handoff_boundary.sql",
        checksum: "808ebf7df06829502e1334a228341c7ac9a7ae6fa04ec2c0e251eb78967149c4",
        sql: include_str!("../../assets/schema/migrations/428_add_agent_end_handoff_boundary.sql"),
    },
    EmbeddedMigration {
        version: 429,
        filename: "429_add_transcript_processing_failures.sql",
        checksum: "39669edef7481e864653433ccb075dfb6ea21340168b3bf81c8465e314ea23d1",
        sql: include_str!(
            "../../assets/schema/migrations/429_add_transcript_processing_failures.sql"
        ),
    },
    EmbeddedMigration {
        version: 430,
        filename: "430_add_run_evidence_and_reports.sql",
        checksum: "7f8eeeeb60bc13f2a5be9b6fdca99eafcd927c03090ae8f147eba4bf78b8736e",
        sql: include_str!("../../assets/schema/migrations/430_add_run_evidence_and_reports.sql"),
    },
    EmbeddedMigration {
        version: 431,
        filename: "431_add_coordination_waits.sql",
        checksum: "0e3fd049adf275f5b385baadb568d1ea30bfcc45f912b41e56a76c2cbe12b5fe",
        sql: include_str!("../../assets/schema/migrations/431_add_coordination_waits.sql"),
    },
    EmbeddedMigration {
        version: 432,
        filename: "432_bind_tool_chat_overlay_to_session_workspace.sql",
        checksum: "107b5c6cdc766d847be29d76dc026bb0d6ac7674a426ffbc2fd15e5aa3202c31",
        sql: include_str!(
            "../../assets/schema/migrations/432_bind_tool_chat_overlay_to_session_workspace.sql"
        ),
    },
    EmbeddedMigration {
        version: 433,
        filename: "433_flatten_gcode_read_policy_disjunction.sql",
        checksum: "06c32298346c003ae4fba342577666418b662fa17f4c4c8e518a15fd0fcdae35",
        sql: include_str!(
            "../../assets/schema/migrations/433_flatten_gcode_read_policy_disjunction.sql"
        ),
    },
    EmbeddedMigration {
        version: 434,
        filename: "434_canonical_task_config_keys.sql",
        checksum: "d170cbbb75ea311a8f768fb53dffec0b72e8ba71b9b6e88da251b2911f5e0170",
        sql: include_str!("../../assets/schema/migrations/434_canonical_task_config_keys.sql"),
    },
    EmbeddedMigration {
        version: 435,
        filename: "435_bind_tool_grants_to_requested_checkout.sql",
        checksum: "f636cf590a56f7ea7e31f07d4eb2dd6bc4379a6c39e23f018dcd42f702cc3e0e",
        sql: include_str!(
            "../../assets/schema/migrations/435_bind_tool_grants_to_requested_checkout.sql"
        ),
    },
    EmbeddedMigration {
        version: 436,
        filename: "436_add_session_heuristic_title_and_reasoning_effort.sql",
        checksum: "6fa7aef5d57f478717db6d50c601ef205dc72c04d9d6fdeaf2b1c2fe83bd8453",
        sql: include_str!(
            "../../assets/schema/migrations/436_add_session_heuristic_title_and_reasoning_effort.sql"
        ),
    },
    EmbeddedMigration {
        version: 437,
        filename: "437_add_ask_artifacts.sql",
        checksum: "760f6ff692279b5f5130c5c5a24e06ac10899685ebea90a73313f1af0b5cc88f",
        sql: include_str!("../../assets/schema/migrations/437_add_ask_artifacts.sql"),
    },
    EmbeddedMigration {
        version: 438,
        filename: "438_rotate_expired_principal.sql",
        checksum: "630000397ba6e8aef4494d73bfa1b325a671c1e6a954c39e5db23b9a22215467",
        sql: include_str!("../../assets/schema/migrations/438_rotate_expired_principal.sql"),
    },
    EmbeddedMigration {
        version: 439,
        filename: "439_retire_linear_github_issue_bridge.sql",
        checksum: "1595df4c23e3052a3848c06c0a812f866fabdbc18d6fbf9bacca7c634ff7adf6",
        sql: include_str!(
            "../../assets/schema/migrations/439_retire_linear_github_issue_bridge.sql"
        ),
    },
    EmbeddedMigration {
        version: 440,
        filename: "440_add_workspaces.sql",
        checksum: "2a9410cd8cb7dcec08f429fdbc1b1f7043cc3f97efc7a3affdbcfb21c166fd52",
        sql: include_str!("../../assets/schema/migrations/440_add_workspaces.sql"),
    },
    EmbeddedMigration {
        version: 441,
        filename: "441_add_coordination_reply_waits.sql",
        checksum: "c0a85147b36e2be3dd401ee4812fb3050863cff96860e1d78fb35610ebc4f44f",
        sql: include_str!("../../assets/schema/migrations/441_add_coordination_reply_waits.sql"),
    },
    EmbeddedMigration {
        version: 442,
        filename: "442_zero_based_refs.sql",
        checksum: "a9751a8ab49b65c1e0ad4c4a540a12f1aa0824cb582bd77c6f474c35d2315697",
        sql: include_str!("../../assets/schema/migrations/442_zero_based_refs.sql"),
    },
    EmbeddedMigration {
        version: 443,
        filename: "443_add_code_communities.sql",
        checksum: "ff143a0c2d040ebd44b5138e717608705e81d42176dece35561802fcd1e06229",
        sql: include_str!("../../assets/schema/migrations/443_add_code_communities.sql"),
    },
    EmbeddedMigration {
        version: 444,
        filename: "444_add_queued_close_reviews.sql",
        checksum: "c58e6345ec07b37f79c423f8dcbeb1a72ce924145abf9880c3cfe58319d0db03",
        sql: include_str!("../../assets/schema/migrations/444_add_queued_close_reviews.sql"),
    },
    EmbeddedMigration {
        version: 445,
        filename: "445_drop_task_validation_system_prompt.sql",
        checksum: "55650f9d4147ec2c37f76512f88bcc5252a5f8247a35b4795b3e49e2b3dca03a",
        sql: include_str!(
            "../../assets/schema/migrations/445_drop_task_validation_system_prompt.sql"
        ),
    },
    EmbeddedMigration {
        version: 446,
        filename: "446_grant_agent_project_resolution.sql",
        checksum: "92af848e93ef46536f40fdb0084dcf5f0fa4bc3b5b7eaf9788ee020c977d3b31",
        sql: include_str!("../../assets/schema/migrations/446_grant_agent_project_resolution.sql"),
    },
    EmbeddedMigration {
        version: 447,
        filename: "447_coordination_wait_live_identity.sql",
        checksum: "7de2a20e9697002df4ca27ca8a85c3a043266a5a622449419e26a73cfdfb11e8",
        sql: include_str!("../../assets/schema/migrations/447_coordination_wait_live_identity.sql"),
    },
    EmbeddedMigration {
        version: 448,
        filename: "448_add_task_delegation.sql",
        checksum: "51c14abba79016cc9c5ff0c045650315fc213420e8694a5713d50d215c49e67b",
        sql: include_str!("../../assets/schema/migrations/448_add_task_delegation.sql"),
    },
    EmbeddedMigration {
        version: 449,
        filename: "449_workspace_default_project.sql",
        checksum: "41cfe81ece42cc02275d859df92ec978a0b768128ea9e8c419560b17d36f016f",
        sql: include_str!("../../assets/schema/migrations/449_workspace_default_project.sql"),
    },
    EmbeddedMigration {
        version: 450,
        filename: "450_drop_session_heuristic_title.sql",
        checksum: "449ae04f4d41057f071eaaae16df9365d6b94f03b725e92202b239369f730cf6",
        sql: include_str!("../../assets/schema/migrations/450_drop_session_heuristic_title.sql"),
    },
    EmbeddedMigration {
        version: 451,
        filename: "451_drop_comms_routing_rules.sql",
        checksum: "96644fa5866262c425fa3a8f43cf74110b4d94a8ebe8511112e5bf48a416b941",
        sql: include_str!("../../assets/schema/migrations/451_drop_comms_routing_rules.sql"),
    },
    EmbeddedMigration {
        version: 452,
        filename: "452_static_plan_review_seats.sql",
        checksum: "f21cc03c96fc7fb82ba45d8864610d3074b83884c3f3098fcb3420a1263ec95c",
        sql: include_str!("../../assets/schema/migrations/452_static_plan_review_seats.sql"),
    },
    EmbeddedMigration {
        version: 453,
        filename: "453_plan_review_source_path.sql",
        checksum: "0be9a127177734dde26314a5abe71aef93eee5609c3a0b3f43798ea7a0a612bc",
        sql: include_str!("../../assets/schema/migrations/453_plan_review_source_path.sql"),
    },
    EmbeddedMigration {
        version: 454,
        filename: "454_memory_surfaced_stats_retire_recall_signals.sql",
        checksum: "dcfa94cb8ecf76c4b782f70d6833c00d3741ca27262b1359a11b2a7e08431326",
        sql: include_str!(
            "../../assets/schema/migrations/454_memory_surfaced_stats_retire_recall_signals.sql"
        ),
    },
    EmbeddedMigration {
        version: 455,
        filename: "455_drop_ask_artifacts.sql",
        checksum: "360581f4e095b3e1ff1fb7e4ef3e6fedd575f3c7f97971ca7124e94500513686",
        sql: include_str!("../../assets/schema/migrations/455_drop_ask_artifacts.sql"),
    },
    EmbeddedMigration {
        version: 456,
        filename: "456_bind_agent_run_overlay_to_requested_worktree.sql",
        checksum: "3d41c9d95760ab93c01a32408e058dfb60982c7c1d89bac79729f5105b0c01cd",
        sql: include_str!(
            "../../assets/schema/migrations/456_bind_agent_run_overlay_to_requested_worktree.sql"
        ),
    },
    EmbeddedMigration {
        version: 457,
        filename: "457_workspace_pane_role.sql",
        checksum: "376fb752cd7f7184f43ba4136170b81e0928eeabe6d534b1c5dd8f80deb2a306",
        sql: include_str!("../../assets/schema/migrations/457_workspace_pane_role.sql"),
    },
    EmbeddedMigration {
        version: 458,
        filename: "458_add_api_keys.sql",
        checksum: "5252f4b282dd302cd629af2d7a7782bd08fe1b232b3bf55e606a02f911e9be7a",
        sql: include_str!("../../assets/schema/migrations/458_add_api_keys.sql"),
    },
    EmbeddedMigration {
        version: 459,
        filename: "459_session_usage_bigint.sql",
        checksum: "d0b0e50196714c6d02cb82ccf2868c1bad4aed977ade712578426128521ebb9b",
        sql: include_str!("../../assets/schema/migrations/459_session_usage_bigint.sql"),
    },
    EmbeddedMigration {
        version: 460,
        filename: "460_checkout_mode.sql",
        checksum: "380af29e9c09940a11f78190c23e776aa6bd1163b03966ae20329b869d8409f4",
        sql: include_str!("../../assets/schema/migrations/460_checkout_mode.sql"),
    },
    EmbeddedMigration {
        version: 461,
        filename: "461_community_input_digest.sql",
        checksum: "9853f9b06e98df0847e79fbd895fc1ce443b8d0582bf8050b64f10d464abaa04",
        sql: include_str!("../../assets/schema/migrations/461_community_input_digest.sql"),
    },
    EmbeddedMigration {
        version: 462,
        filename: "462_retire_maintenance_epochs.sql",
        checksum: "3b17b11dc740d4861b96ad2f81aabdda92e544601590293f28911b2b02709e01",
        sql: include_str!("../../assets/schema/migrations/462_retire_maintenance_epochs.sql"),
    },
    EmbeddedMigration {
        version: 463,
        filename: "463_usage_ledger.sql",
        checksum: "46f83c0634688b4404a511f5a1310cf3acea968f33a74cf98877c8b93fddf4bf",
        sql: include_str!("../../assets/schema/migrations/463_usage_ledger.sql"),
    },
    EmbeddedMigration {
        version: 464,
        filename: "464_preserve_rotated_credential_drain.sql",
        checksum: "5690e3755f9b78d94617b71e72a8c4584bf5adaf8d0fde4e3d1093c1ce3fc621",
        sql: include_str!(
            "../../assets/schema/migrations/464_preserve_rotated_credential_drain.sql"
        ),
    },
    EmbeddedMigration {
        version: 465,
        filename: "465_token_event_retention.sql",
        checksum: "b9ce19c5bc0b15a9f14e4bc29ea9ccb03babf3cb50303f0e126125ecc562c23d",
        sql: include_str!("../../assets/schema/migrations/465_token_event_retention.sql"),
    },
    EmbeddedMigration {
        version: 466,
        filename: "466_bounded_managed_rotation_drain.sql",
        checksum: "54b6d53ceb2c903e1089861d250138aecf9bc6b319fc35bc11c86494e3e884e4",
        sql: include_str!("../../assets/schema/migrations/466_bounded_managed_rotation_drain.sql"),
    },
    EmbeddedMigration {
        version: 467,
        filename: "467_assignment_derived_review_code_scope.sql",
        checksum: "b2181969b74d9d6b11ef6a8da759d133cb3cf417ee7dcf2552977af06507d99e",
        sql: include_str!(
            "../../assets/schema/migrations/467_assignment_derived_review_code_scope.sql"
        ),
    },
    EmbeddedMigration {
        version: 468,
        filename: "468_terminal_host_epochs.sql",
        checksum: "1b951a76d7d0ca3d54e686562b29c0d31a193b08d155b3fb8f5e4788eefa6665",
        sql: include_str!("../../assets/schema/migrations/468_terminal_host_epochs.sql"),
    },
    EmbeddedMigration {
        version: 469,
        filename: "469_config_active_state.sql",
        checksum: "9c78dbff228b0486c2513b3a371a9cea226e8ef9fe75e47183a02d5c9f13cb3f",
        sql: include_str!("../../assets/schema/migrations/469_config_active_state.sql"),
    },
    EmbeddedMigration {
        version: 470,
        filename: "470_validation_run_records.sql",
        checksum: "132991cb36fcbb4bcff275b7b5647b1a20321b555649fa66099bb557b4483c66",
        sql: include_str!("../../assets/schema/migrations/470_validation_run_records.sql"),
    },
    EmbeddedMigration {
        version: 471,
        filename: "471_code_overlay_pins.sql",
        checksum: "0442fc0551a1959898df7feebaf0ca03ebeb170a25febb00c3a2e73c256da751",
        sql: include_str!("../../assets/schema/migrations/471_code_overlay_pins.sql"),
    },
    EmbeddedMigration {
        version: 472,
        filename: "472_retire_build_and_stages.sql",
        checksum: "a6bd5db43c27fc1da00014f741440797d50c7e3aab3926b2b1b737c0aebdb68c",
        sql: include_str!("../../assets/schema/migrations/472_retire_build_and_stages.sql"),
    },
    EmbeddedMigration {
        version: 473,
        filename: "473_drop_retired_task_validation_config.sql",
        checksum: "c1677080e1d8274ebd424b538e6a4805d0e27135d770a6845c277402a7c8af99",
        sql: include_str!(
            "../../assets/schema/migrations/473_drop_retired_task_validation_config.sql"
        ),
    },
    EmbeddedMigration {
        version: 474,
        filename: "474_registered_checkout_read_scope.sql",
        checksum: "c505c7916c763265ddf70aba19e3e87de637679e17225afcb867ad0473a87944",
        sql: include_str!("../../assets/schema/migrations/474_registered_checkout_read_scope.sql"),
    },
    EmbeddedMigration {
        version: 475,
        filename: "475_recover_revoked_live_agent_principals.sql",
        checksum: "17bfb099c85047b3427f1ed8dc828510f62eda43dc869752767425cbb7b46533",
        sql: include_str!(
            "../../assets/schema/migrations/475_recover_revoked_live_agent_principals.sql"
        ),
    },
    EmbeddedMigration {
        version: 476,
        filename: "476_runbook_review_state.sql",
        checksum: "96e78d126ce515203ed4484682389e2ab99360cb107f30c40ed652645d0c374a",
        sql: include_str!("../../assets/schema/migrations/476_runbook_review_state.sql"),
    },
    EmbeddedMigration {
        version: 477,
        filename: "477_runbook_task_states.sql",
        checksum: "dd1caa8e162f9e3535bd21d527d0d9c8a9687aae129974cba78e3f379a1edcf9",
        sql: include_str!("../../assets/schema/migrations/477_runbook_task_states.sql"),
    },
    EmbeddedMigration {
        version: 478,
        filename: "478_code_pin_source_read_scope.sql",
        checksum: "8ebfda5ca6488116f6fe4e09d44d268358c6204ad606b0e444453c744b67d9cf",
        sql: include_str!("../../assets/schema/migrations/478_code_pin_source_read_scope.sql"),
    },
    EmbeddedMigration {
        version: 479,
        filename: "479_code_file_state_cross_machine_read_scope.sql",
        checksum: "7906ef290f744488c3ce0bb70594dc083ae91474d8cb37cefc24765db1e002cc",
        sql: include_str!(
            "../../assets/schema/migrations/479_code_file_state_cross_machine_read_scope.sql"
        ),
    },
    EmbeddedMigration {
        version: 480,
        filename: "480_code_overlay_pin_gaps.sql",
        checksum: "068d6d65ddbe2f807613bb822690af2eef323feaf543669ccdd2ff97df7917ac",
        sql: include_str!("../../assets/schema/migrations/480_code_overlay_pin_gaps.sql"),
    },
    EmbeddedMigration {
        version: 481,
        filename: "481_managed_principal_revoked.sql",
        checksum: "87f8150f6bd9efe3dfbcb02c2f66479ec7c4c70cc347f9009de902a7657dfddd",
        sql: include_str!("../../assets/schema/migrations/481_managed_principal_revoked.sql"),
    },
    EmbeddedMigration {
        version: 482,
        filename: "482_query_readonly_role.sql",
        checksum: "008a0667fa4ca5fe08b4f1c40845edca39a45fdd13330a72f82804c90ca6c227",
        sql: include_str!("../../assets/schema/migrations/482_query_readonly_role.sql"),
    },
    EmbeddedMigration {
        version: 483,
        filename: "483_statement_scoped_code_authorization.sql",
        checksum: "8596eeff10c2b96b443bcf33b97dd1618a140b658734bc11109971bd675fd9b1",
        sql: include_str!(
            "../../assets/schema/migrations/483_statement_scoped_code_authorization.sql"
        ),
    },
    EmbeddedMigration {
        version: 484,
        filename: "484_task_review_authority.sql",
        checksum: "336cfd2ed1bc8394dd5fcfc8285110e0a8aa466e552c525217568ea58d0e1066",
        sql: include_str!("../../assets/schema/migrations/484_task_review_authority.sql"),
    },
    EmbeddedMigration {
        version: 485,
        filename: "485_declarative_task_criteria.sql",
        checksum: "193b38a2da3b623d8e934e1d418d33e02641ae525d23e7851e450a7e6cbf3ae7",
        sql: include_str!("../../assets/schema/migrations/485_declarative_task_criteria.sql"),
    },
    EmbeddedMigration {
        version: 486,
        filename: "486_inter_session_attachments.sql",
        checksum: "8cb4c6d9209e594405b0e3359a3287c71c31e5477c612cd5cf7335d5694269a3",
        sql: include_str!("../../assets/schema/migrations/486_inter_session_attachments.sql"),
    },
    EmbeddedMigration {
        version: 487,
        filename: "487_comms_message_destination_key.sql",
        checksum: "1e898da4b4e8ce5f59a0be683687fff4abb34a121d7e2945e0bef18e70971068",
        sql: include_str!("../../assets/schema/migrations/487_comms_message_destination_key.sql"),
    },
    EmbeddedMigration {
        version: 488,
        filename: "488_reply_waits_skip_daemon_receipts.sql",
        checksum: "fb5b29fd8a17582f6ca84dc0b4ae19e7c95abc9c60a632a1f2c3cd72c26693ef",
        sql: include_str!(
            "../../assets/schema/migrations/488_reply_waits_skip_daemon_receipts.sql"
        ),
    },
    EmbeddedMigration {
        version: 489,
        filename: "489_session_startup_marks.sql",
        checksum: "fe7e5507c77bffaa5724bc2a47466f79d2476a4d4e4d87e71724d18beb032ace",
        sql: include_str!("../../assets/schema/migrations/489_session_startup_marks.sql"),
    },
    EmbeddedMigration {
        version: 490,
        filename: "490_grant_plan_coverage_reads.sql",
        checksum: "531bf6fd9c8f37232a2deefa28c2433639d6b0a9d04f7612d1ee632ecf4ec6de",
        sql: include_str!("../../assets/schema/migrations/490_grant_plan_coverage_reads.sql"),
    },
    EmbeddedMigration {
        version: 491,
        filename: "491_worktree_notes.sql",
        checksum: "19ff29bc58e2cba31705bf9e8c186fb7348bffac52f4a615110bf7192240c870",
        sql: include_str!("../../assets/schema/migrations/491_worktree_notes.sql"),
    },
    EmbeddedMigration {
        version: 492,
        filename: "492_scope_role_sweeps_to_owning_hub.sql",
        checksum: "f73c703a077253bc9e539fa3409c6c856dc871ba36d916f436d1f6be5fc6c211",
        sql: include_str!("../../assets/schema/migrations/492_scope_role_sweeps_to_owning_hub.sql"),
    },
    EmbeddedMigration {
        version: 493,
        filename: "493_token_event_per_key_archive.sql",
        checksum: "a91fb9ab01e17ef35047ec9282f1dbe66af7e67f9c7cb86db19e0b8339634679",
        sql: include_str!("../../assets/schema/migrations/493_token_event_per_key_archive.sql"),
    },
    EmbeddedMigration {
        version: 494,
        filename: "494_code_index_reconcile_receipts.sql",
        checksum: "f450128071ac171b519d75b47c94770023288ef49d901b2d6cbb5887a83c65b6",
        sql: include_str!("../../assets/schema/migrations/494_code_index_reconcile_receipts.sql"),
    },
    EmbeddedMigration {
        version: 495,
        filename: "495_session_startup_pins.sql",
        checksum: "933dbf554b1b1b2eb248a8c43cfe71febfef9159d4e1d115b4dcdb890c444533",
        sql: include_str!("../../assets/schema/migrations/495_session_startup_pins.sql"),
    },
    EmbeddedMigration {
        version: 496,
        filename: "496_session_status_line.sql",
        checksum: "2a0511ee870e9603ce1773a344b80f72d3ae00de9009e31fdf12d104f9c0c743",
        sql: include_str!("../../assets/schema/migrations/496_session_status_line.sql"),
    },
    EmbeddedMigration {
        version: 497,
        filename: "497_drop_session_titles.sql",
        checksum: "1422055d191cb7c7c488995a5b23667d77b4c47eb5a0e6b64eac04239047c14b",
        sql: include_str!("../../assets/schema/migrations/497_drop_session_titles.sql"),
    },
    EmbeddedMigration {
        version: 498,
        filename: "498_session_status_line_control_check.sql",
        checksum: "81166e87a4295fda233c9e265ee33136a9bcd1dcfcf1f0f93bbcdbac2329cb29",
        sql: include_str!(
            "../../assets/schema/migrations/498_session_status_line_control_check.sql"
        ),
    },
    EmbeddedMigration {
        version: 499,
        filename: "499_skills_live_name_slots.sql",
        checksum: "fa41e53264261e7da9f476975a473ffa41d398b2356204a1e0d31b8bff0ff33a",
        sql: include_str!("../../assets/schema/migrations/499_skills_live_name_slots.sql"),
    },
    EmbeddedMigration {
        version: 500,
        filename: "500_status_report_note_eta.sql",
        checksum: "56fb2c89e3ab001a65e2fb5f5aade6c7e187d547f62de4f21772d67b404c5bcf",
        sql: include_str!("../../assets/schema/migrations/500_status_report_note_eta.sql"),
    },
    EmbeddedMigration {
        version: 501,
        filename: "501_status_report_deliveries.sql",
        checksum: "77e0e92492ddfc721a6200ea65a03261d9f1af9ac2d054c5b7276e74e455ab5d",
        sql: include_str!("../../assets/schema/migrations/501_status_report_deliveries.sql"),
    },
    EmbeddedMigration {
        version: 502,
        filename: "502_retired_terminal_rows.sql",
        checksum: "6223507681d79e2d3e61268a536ad30c2bacc007dc15a29cbea2bfffe2f73058",
        sql: include_str!("../../assets/schema/migrations/502_retired_terminal_rows.sql"),
    },
    EmbeddedMigration {
        version: 503,
        filename: "503_native_only_terminals.sql",
        checksum: "f35a846e2726027cbc55aef908a5269ceee49d6feab12a12eb09884799728bd3",
        sql: include_str!("../../assets/schema/migrations/503_native_only_terminals.sql"),
    },
    EmbeddedMigration {
        version: 504,
        filename: "504_terminal_last_bound_session.sql",
        checksum: "3d5229a3ad978f78c920fd6ce522a75f642ed1e7a3d83e54e95da99fb8834e6c",
        sql: include_str!("../../assets/schema/migrations/504_terminal_last_bound_session.sql"),
    },
    EmbeddedMigration {
        version: 505,
        filename: "505_code_index_orphan_check.sql",
        checksum: "80afe50e7098e9d0852f41aee464ae36ae767e38965b8504347ee405aa9e9648",
        sql: include_str!("../../assets/schema/migrations/505_code_index_orphan_check.sql"),
    },
    EmbeddedMigration {
        version: 506,
        filename: "506_code_overlay_retirement_pin_hashes.sql",
        checksum: "7b32fbb4f242ceb9fc73ea51272aab83171cb6ddbd2ecb7bf71d867d9ead06b2",
        sql: include_str!(
            "../../assets/schema/migrations/506_code_overlay_retirement_pin_hashes.sql"
        ),
    },
    EmbeddedMigration {
        version: 507,
        filename: "507_project_file_mutations.sql",
        checksum: "80095e4115eb07cc221c019eb6de670e2dda6820ab5457e8c5ab41451e11e246",
        sql: include_str!("../../assets/schema/migrations/507_project_file_mutations.sql"),
    },
    EmbeddedMigration {
        version: 508,
        filename: "508_session_agent_definition_bindings.sql",
        checksum: "abba8604ff684fa1b7490800d6757baeeb1e00853f3ca9d3386f95dc8e747416",
        sql: include_str!(
            "../../assets/schema/migrations/508_session_agent_definition_bindings.sql"
        ),
    },
    EmbeddedMigration {
        version: 509,
        filename: "509_merge_resolution_git_operation.sql",
        checksum: "3d03d8d356309af7f503cfe382df31632955209cbc3b197425219ecfcb7bfa77",
        sql: include_str!("../../assets/schema/migrations/509_merge_resolution_git_operation.sql"),
    },
    EmbeddedMigration {
        version: 510,
        filename: "510_pipeline_execution_failure_error.sql",
        checksum: "b85d7f89dcaf6d2397376d922f4bbaeabe530aaed5d298e06b2206bad9f43355",
        sql: include_str!(
            "../../assets/schema/migrations/510_pipeline_execution_failure_error.sql"
        ),
    },
    EmbeddedMigration {
        version: 511,
        filename: "511_preload_settings_reader.sql",
        checksum: "d0332f858066106d5db5a4e6c8ddedb2317c45c0a3299254eccb8be20999dbda",
        sql: include_str!("../../assets/schema/migrations/511_preload_settings_reader.sql"),
    },
    EmbeddedMigration {
        version: 512,
        filename: "512_interactive_role_expiry_slack.sql",
        checksum: "a629538aa592ab7665a1ddcbc1ab3a6cb9f855f6c0647c7ea77e8b6c09ce7a20",
        sql: include_str!("../../assets/schema/migrations/512_interactive_role_expiry_slack.sql"),
    },
    EmbeddedMigration {
        version: 513,
        filename: "513_interactive_principal_finite_expiry.sql",
        checksum: "e8ef44db658e7f2610961d491549b6e0cd619ecc044a1aad05f14b5dcd0837dc",
        sql: include_str!(
            "../../assets/schema/migrations/513_interactive_principal_finite_expiry.sql"
        ),
    },
    EmbeddedMigration {
        version: 514,
        filename: "514_cron_run_output_metadata.sql",
        checksum: "f9f9a8a58bc0a3d3f2853326a6b52ebc64815aa1cb96385b6bd2c1046a7b5fee",
        sql: include_str!("../../assets/schema/migrations/514_cron_run_output_metadata.sql"),
    },
    EmbeddedMigration {
        version: 515,
        filename: "515_allow_crossing_messages.sql",
        checksum: "7e2b8edfd02170dd14bb1c93734a9b973abb92c428d7651350f900f839da5c3e",
        sql: include_str!("../../assets/schema/migrations/515_allow_crossing_messages.sql"),
    },
    EmbeddedMigration {
        version: 516,
        filename: "516_scoped_code_index_write_fence.sql",
        checksum: "446f74a24d0d9c29ffdcf3aaacf2d7d667cb69c9e75d0881319418c2393fb875",
        sql: include_str!("../../assets/schema/migrations/516_scoped_code_index_write_fence.sql"),
    },
    EmbeddedMigration {
        version: 517,
        filename: "517_loop_progress_call_index.sql",
        checksum: "a98781c7c20bd705f24ee3249bbcd8b9b2ab906bbc9cf7c3b14bade5441889d5",
        sql: include_str!("../../assets/schema/migrations/517_loop_progress_call_index.sql"),
    },
    EmbeddedMigration {
        version: 518,
        filename: "518_pending_session_end.sql",
        checksum: "17a13817a3c16a8841c724f570071e15a1a6f6e50e254335cf0fa602921cff5d",
        sql: include_str!("../../assets/schema/migrations/518_pending_session_end.sql"),
    },
    EmbeddedMigration {
        version: 519,
        filename: "519_worktree_cleanup_proof.sql",
        checksum: "b40d6ebaa6ffc046ca3ac275fe894925712ee5ae604e82d90fa5ead00b4bcec6",
        sql: include_str!("../../assets/schema/migrations/519_worktree_cleanup_proof.sql"),
    },
    EmbeddedMigration {
        version: 520,
        filename: "520_pipeline_execution_launch_scope.sql",
        checksum: "fc068d034ec37b153547b51ebdfd924faed6ad8604b1a42fe1af5eeb1717e2d7",
        sql: include_str!("../../assets/schema/migrations/520_pipeline_execution_launch_scope.sql"),
    },
    EmbeddedMigration {
        version: 521,
        filename: "521_fence_agent_run_credentials.sql",
        checksum: "a17781e410618839cedcd87555cc39958822dac7ded65cf53a973b9413d37f0e",
        sql: include_str!("../../assets/schema/migrations/521_fence_agent_run_credentials.sql"),
    },
    EmbeddedMigration {
        version: 522,
        filename: "522_teams_verified_routes.sql",
        checksum: "fc79b8799855ff9447fb0e84251650cca1ce40f48427047bb47ef373ef5faba5",
        sql: include_str!("../../assets/schema/migrations/522_teams_verified_routes.sql"),
    },
    EmbeddedMigration {
        version: 523,
        filename: "523_add_pane_wake_policy.sql",
        checksum: "cacd79e23ae6964001ab88886954cdb51b3f73b6313da93f1055d092b417c3bd",
        sql: include_str!("../../assets/schema/migrations/523_add_pane_wake_policy.sql"),
    },
];
// Numbered migrations after canonical baseline@420 land here.
const _: &str = include_str!("../../assets/schema/migrations/.gitkeep");

/// Earlier receipts whose applied SQL converges to the current schema.
pub(crate) const PRIOR_RECEIPT_CHECKSUMS: &[(i32, &str)] = &[
    (
        419,
        "a361cb10d591e82aeb0e1ce04eb09e64e468ef571dcd3ae492eccb16cbb4ce81",
    ),
    // Migration 465 adds the same event_at index to already-applied baseline@420.
    (
        420,
        "f8e4cea2f63769a2fd2b32a93a56574c4fda3d335a745aa0970cfea6a2596b55",
    ),
    // The first 476/477 release, before they lifted the criteria check for legacy rows.
    // A hub that applied them reached the same schema.
    (
        476,
        "312351fc7cd41c66d8cc3c35d9db9c06e25e09accf1faf96080cc0758754b041",
    ),
    (
        477,
        "5898d9726be534c13aa9d0764188918b38a8b37288738f21a106fdff84f0e099",
    ),
];

pub(crate) fn is_prior_baseline_receipt(version: i32, filename: &str, checksum: &str) -> bool {
    version < BASELINE_VERSION
        && filename == format!("baseline@{version}")
        && PRIOR_RECEIPT_CHECKSUMS
            .iter()
            .any(|(prior_version, prior_checksum)| {
                *prior_version == version && *prior_checksum == checksum
            })
}

pub(crate) fn root_hash() -> String {
    let mut digest = Sha256::new();
    hash_part(&mut digest, &baseline_filename(), BASELINE_CHECKSUM);
    for migration in MIGRATIONS {
        hash_part(&mut digest, migration.filename, migration.checksum);
    }
    hash_bytes(
        &mut digest,
        "seed.manifest.json",
        SEED_MANIFEST_JSON.as_bytes(),
    );
    hash_bytes(
        &mut digest,
        "catalog.manifest.json",
        CATALOG_MANIFEST_JSON.as_bytes(),
    );
    hex_digest(digest.finalize().as_slice())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_digest(Sha256::digest(bytes).as_slice())
}

fn hash_part(digest: &mut Sha256, name: &str, checksum: &str) {
    digest.update(name.as_bytes());
    digest.update([0]);
    digest.update(checksum.as_bytes());
    digest.update([0]);
}

fn hash_bytes(digest: &mut Sha256, name: &str, bytes: &[u8]) {
    hash_part(digest, name, &sha256_hex(bytes));
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut output, "{byte:02x}").expect("writing to String cannot fail");
    }
    output
}
