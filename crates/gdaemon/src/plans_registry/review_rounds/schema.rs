use serde_json::{Map, Value, json};

use gobby_plans::review::LANES;

use super::Verb;

pub(super) fn definition(verb: Verb) -> (&'static str, &'static str, Value) {
    let text = json!({"type": "string"});
    match verb {
        Verb::Prepare => (
            "prepare_plan_review_round",
            "Capture immutable, server-hashed evidence for one plan review round.",
            json!({
                "type": "object",
                "properties": {
                    "plan_path": text,
                    "round_number": {"type": "integer", "minimum": 1},
                    "project": {"type": "string", "description": crate::plans_registry::PROJECT},
                    "session_id": {"type": "string", "description": "Interactive review session UUID. If supplied, it must match the admitted caller."},
                    "task_id": {"type": "string", "description": "Stage-bound task UUID; task_id and stage must be supplied together. Omit arguments.session_id; wrapper-level caller session context is allowed."},
                    "stage": {"type": "string", "description": "Stage name for the task-bound review attempt; task_id and stage must be supplied together, without arguments.session_id."}
                },
                "required": ["plan_path", "round_number"],
                "examples": [
                    {"plan_path": ".gobby/plans/example.md", "round_number": 1},
                    {"plan_path": ".gobby/plans/example.md", "round_number": 1, "session_id": "21000000-0000-4000-8000-000000000001"},
                    {"plan_path": ".gobby/plans/example.md", "round_number": 1, "task_id": "21000000-0000-4000-8000-000000000002", "stage": "plan_review"}
                ]
            }),
        ),
        Verb::Snapshot => (
            "get_plan_review_snapshot",
            "Return the immutable UTF-8 snapshot reviewed by the adversary.",
            evidence_schema(json!({}), &[]),
        ),
        Verb::Bind => (
            "bind_static_review_seats",
            "Evidence owner binds an unspawned interactive round to exact Writer and coordinator session UUIDs. Binding is immutable and mutually exclusive with an agent run; an elapsed preparation lease may be renewed only while this is the current unchanged attempt. For evidence prepared before source paths were persisted, pass the original absolute registered plan_path to recover its checkout.",
            evidence_schema(
                json!({
                    "writer_session_id": {"type": "string", "description": "Persisted Writer session UUID, not a human-readable session ref."},
                    "coordinator_session_id": {"type": "string", "description": "Persisted coordinator session UUID, not a session ref."},
                    "plan_path": {"type": "string", "description": "Original absolute plan path for a pre-migration evidence row."}
                }),
                &["writer_session_id", "coordinator_session_id"],
            ),
        ),
        Verb::Coverage => (
            "validate_plan_review_coverage",
            "Read-only validation of all review lanes, dispositions, and source hashes.",
            evidence_schema(
                coverage_properties(),
                &[
                    "lane_results",
                    "candidate_dispositions",
                    "shadow_manifest_status",
                ],
            ),
        ),
        Verb::Finalize => (
            "finalize_plan_review_evidence",
            "Atomically finalize evidence with its canonical durable round result.",
            evidence_schema(
                json!({"round_result": {"type": "object"}}),
                &["round_result"],
            ),
        ),
        Verb::Expire => (
            "expire_plan_review_evidence",
            "Expire evidence after spawn/bind failure or a provably dead attempt. For a static round with an ended seat, a live bound seat may retire it; if all seats ended, a live project session may retire it. Start a fresh review round afterward.",
            evidence_schema(
                json!({"spawn_failed": {"type": "boolean", "default": false}}),
                &[],
            ),
        ),
        Verb::Mint => (
            "checkpoint_plan_review_lesson_mint",
            "Checkpoint the terminal lesson-mint result for an interactive approval.",
            evidence_schema(
                json!({
                    "status": {"type": "string", "enum": ["minted", "failed", "none"]},
                    "detail": {"type": "object"}
                }),
                &["status", "detail"],
            ),
        ),
        Verb::Verify => (
            "verify_plan_unchanged",
            "Compare reviewed plan sections with the immutable evidence manifest.",
            evidence_schema(json!({"plan_path": text}), &["plan_path"]),
        ),
        Verb::DeriveReviewManifest => (
            "derive_plan_review_manifest",
            "Derive canonical manifest entries from the immutable review snapshot.",
            evidence_schema(
                json!({"routing_decisions": {"type": "object"}}),
                &["routing_decisions"],
            ),
        ),
        Verb::ApplyReviewManifest => (
            "apply_plan_review_manifest",
            "Apply the evidence-bound canonical manifest as the admitted coordinator.",
            evidence_schema(
                json!({"plan_path": text, "round_result": {"type": "object"}}),
                &["plan_path", "round_result"],
            ),
        ),
        Verb::DeriveHandoffManifest => (
            "derive_plan_handoff_manifest",
            "Derive a canonical manifest and its source and rendered plan hashes.",
            handoff_schema(false),
        ),
        Verb::ApplyHandoffManifest => (
            "apply_plan_handoff_manifest",
            "Publish the canonical handoff manifest if its source and rendered hashes match.",
            handoff_schema(true),
        ),
        Verb::ApplyRepairs => (
            "apply_plan_review_repairs",
            "Apply accepted typed repairs from a finalized rejection as its writer.",
            evidence_schema(
                json!({"accepted_finding_ids": {"type": "array", "items": {"type": "string"}}}),
                &["accepted_finding_ids"],
            ),
        ),
        Verb::RenderChangelog => (
            "render_plan_changelog_round",
            "Render the canonical checkpoint for a review round.",
            evidence_schema(json!({"round_result": {"type": "object"}}), &[]),
        ),
        Verb::AppendChangelog => (
            "append_plan_changelog_round",
            "Atomically append changelog prose and the canonical review checkpoint.",
            evidence_schema(
                json!({"prose": text, "round_result": {"type": "object"}}),
                &["prose"],
            ),
        ),
    }
}

fn handoff_schema(apply: bool) -> Value {
    let mut properties = json!({
        "plan_path": {"type": "string"},
        "routing_decisions": {"type": "object"},
        "project": {"type": "string", "description": crate::plans_registry::PROJECT}
    });
    let mut required = vec!["plan_path", "routing_decisions"];
    if apply {
        for field in ["source_plan_hash", "rendered_plan_hash", "manifest_digest"] {
            properties[field] = json!({"type": "string"});
            required.push(field);
        }
    }
    json!({"type": "object", "properties": properties, "required": required})
}

fn evidence_schema(properties: Value, fields: &[&str]) -> Value {
    let mut all = Map::from_iter([("evidence_id".to_owned(), json!({"type": "string"}))]);
    if let Value::Object(properties) = properties {
        all.extend(properties);
    }
    let required = std::iter::once("evidence_id")
        .chain(fields.iter().copied())
        .collect::<Vec<_>>();
    json!({"type": "object", "properties": all, "required": required})
}

fn coverage_properties() -> Value {
    let citations = json!({
        "type": "array", "minItems": 1,
        "description": "Non-empty; every cited path is rehashed against the working tree.",
        "items": {
            "type": "object",
            "description": "A repository file this lane read; coverage rehashes every cited path against the working tree.",
            "properties": {
                "path": {"type": "string", "description": "Repository-relative path of a file this lane actually read."},
                "sha256": {"type": "string", "description": "Lowercase hexadecimal SHA-256 of the cited file's current bytes."},
                "line_start": {"type": "integer", "minimum": 1, "description": "Optional span start."},
                "line_end": {"type": "integer", "minimum": 1, "description": "Optional span end; must not precede line_start."}
            },
            "required": ["path", "sha256"]
        }
    });
    let candidate = json!({
        "type": "object",
        "properties": {
            "candidate_id": {"type":"string", "description": "Non-empty and unique across every lane in this submission."},
            "violated_invariant": {"type":"string", "description": "Non-empty."},
            "suggested_fix": {"type":"string", "description": "Non-empty."},
            "section_ids": {"type":"array", "items":{"type":"string"}, "minItems":1, "uniqueItems":true,
                "description": "Non-empty subset of the plan's deliverable section ids."},
            "confidence": {"type":"number", "minimum":0, "maximum":1},
            "source_citations": citations,
            "adjacent_sites_checked": {"type":"array", "items":{"type":"string"}, "uniqueItems":true,
                "description": "Repository paths swept for the same defect class; may be empty."}
        },
        "required": ["candidate_id", "violated_invariant", "suggested_fix", "section_ids",
                     "confidence", "source_citations", "adjacent_sites_checked"]
    });
    let lanes = LANES.map(|(id, _)| id);
    let pinned = LANES
        .iter()
        .map(|(id, status)| format!("{id}={status}"))
        .collect::<Vec<_>>()
        .join("; ");
    json!({
        "lane_results": {
            "type": "array", "minItems": lanes.len(), "maxItems": lanes.len(),
            "description": "One result per review lane, in any order.",
            "items": {
                "type": "object",
                "properties": {
                    "lane_id": {"type": "string", "enum": lanes},
                    "status": {"type": "string", "enum": ["completed", "delegated-verified"],
                               "description": format!("Pinned per lane: {pinned}")},
                    "section_ids_checked": {"type": "array", "items": {"type":"string"}, "uniqueItems": true,
                        "description": "Every deliverable section id in the plan, exactly once."},
                    "source_citations": citations,
                    "candidate_issues": {"type":"array", "items": candidate}
                },
                "required": ["lane_id", "status", "section_ids_checked", "source_citations", "candidate_issues"]
            }
        },
        "candidate_dispositions": {
            "type": "object",
            "properties": {
                "cross_lane_interaction_complete": {"const": true},
                "adjacent_variant_complete": {"const": true},
                "items": {"type":"array", "items":{
                    "type": "object",
                    "properties": {
                        "candidate_id": {"type":"string", "description":"Exactly one disposition per candidate_issues candidate_id."},
                        "disposition": {"type":"string", "enum":["emitted_finding", "dismissed"]},
                        "reason": {"type":"string", "description":"Non-empty."},
                        "finding_id": {"type":"string", "description":"Required when disposition is emitted_finding; unique across this submission."}
                    },
                    "required": ["candidate_id", "disposition", "reason"]
                }}
            },
            "required": ["cross_lane_interaction_complete", "adjacent_variant_complete", "items"]
        },
        "shadow_manifest_status": {
            "type": "object",
            "description": "The exact derive_plan_review_manifest result, passed unmodified; its transport-only ok flag is accepted. When the proxy offloaded that result, pass it without manifest_entries: status, routing_decisions, manifest_digest and entry_count, each unchanged.",
            "properties": {
                "ok": {"type":"boolean", "description":"Transport-only flag the MCP tool adds; accepted when true."},
                "status": {"type":"string", "enum":["valid", "invalid"]},
                "routing_decisions": {"type":"object", "description":"Echoed back exactly as passed to derive_plan_review_manifest."},
                "manifest_entries": {"type":"array", "items":{"type":"object"},
                    "description":"Present when status is valid; omitted when the proxy offloaded the derivation, since manifest_digest binds the entries."},
                "manifest_digest": {"type":"string", "pattern":"^[0-9a-f]{64}$"},
                "entry_count": {"type":"integer", "minimum":0},
                "diagnostics": {"type":"array", "items":{"type":"object"}, "description":"Present when status is invalid."}
            },
            "required": ["status", "routing_decisions"]
        }
    })
}
