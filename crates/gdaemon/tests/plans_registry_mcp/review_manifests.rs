use super::*;
use std::os::unix::fs::MetadataExt;

const TOOLS: &[(&str, bool, &[&str])] = &[
    (
        "derive_plan_review_manifest",
        true,
        &["evidence_id", "routing_decisions"],
    ),
    (
        "apply_plan_review_manifest",
        false,
        &["evidence_id", "plan_path", "round_result"],
    ),
    (
        "derive_plan_handoff_manifest",
        true,
        &["plan_path", "routing_decisions"],
    ),
    (
        "apply_plan_handoff_manifest",
        false,
        &[
            "plan_path",
            "routing_decisions",
            "source_plan_hash",
            "rendered_plan_hash",
            "manifest_digest",
        ],
    ),
    (
        "apply_plan_review_repairs",
        false,
        &["evidence_id", "accepted_finding_ids"],
    ),
    (
        "append_plan_changelog_round",
        false,
        &["evidence_id", "prose"],
    ),
    ("render_plan_changelog_round", true, &["evidence_id"]),
];

#[test]
fn schema_and_default_route() -> Result<()> {
    let registry = registry(pool("postgresql://test@127.0.0.1:1/test")?)?;
    let routing = BackendTable::compiled_default(&registry);
    for (name, read_only, required) in TOOLS {
        let entry = registry.tool(SERVER, name).with_context(|| *name)?;
        assert_eq!(routing.backend(SERVER, name), Backend::Proxy, "{name}");
        assert_eq!(entry.read_only(), *read_only, "{name}");
        assert_eq!(entry.input_schema()["type"], "object", "{name}");
        assert_eq!(entry.input_schema()["required"], json!(required), "{name}");
        let case = recording(&format!("{name}_ok"))?;
        for field in case["invocation"]["arguments"].as_object().unwrap().keys() {
            assert!(
                entry.input_schema()["properties"].get(field).is_some(),
                "{name}.{field}"
            );
        }
    }
    Ok(())
}

fn recorded_fixture(hub: &Hub, suffix: &str) -> Result<(ReviewFixture, Value, Value)> {
    // Use the recorder's fixed alpha for the canonical checkpoint bytes and hashes.
    const PILOT_NS: Uuid = Uuid::from_u128(0x5d1e_0c6a_2b47_4f0e_9a3c_7e1f_2d4b_6a80);
    let case = recording(suffix)?;
    let case_name = case["name"].as_str().context("recorded case name")?;
    let reviewer = Uuid::new_v5(&PILOT_NS, format!("{case_name}/alpha/session").as_bytes());
    let fixture = ReviewFixture::create_with_session(hub, Some(reviewer))?;
    let file = case["seed"]
        .as_array()
        .context("recorded seed")?
        .iter()
        .find_map(|step| step["file"]["text"].as_str())
        .context("recorded plan file")?;
    fs::write(fixture.plan(), file)?;
    let mut args = case["invocation"]["arguments"].clone();
    if let Some(path) = args["plan_path"].as_str() {
        let root = fixture.checkout.root().canonicalize()?;
        args["plan_path"] =
            json!(path.replace("@checkout@", root.to_str().context("checkout root")?));
    }
    if args.get("project").is_some() {
        args["project"] = json!(fixture.project());
    }
    recorded_start(hub, &fixture, &case, &args)?;
    Ok((fixture, case, args))
}

fn replay_manifest_recording(suffix: &str) -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, case, args) = recorded_fixture(&hub, suffix)?;
    let tool = case["invocation"]["tool"]
        .as_str()
        .context("recorded tool")?;
    let participant = match case["credential"].as_str() {
        Some("session:alpha") => 0,
        Some("session:beta") => 1,
        Some("session:gamma") => 2,
        other => anyhow::bail!("unknown recorded credential: {other:?}"),
    };
    let before = fs::read(fixture.plan())?;
    let rows = fixture.rows(&hub);
    let mut expected = case["response"]
        .get("result")
        .unwrap_or(&case["response"])
        .clone();
    if expected["ok"] == false {
        expected.as_object_mut().unwrap().remove("success");
    }
    let mut actual = fixture
        .call(&hub, &registry, participant, tool, args.clone())
        .with_context(|| format!("{suffix}: invoke native candidate"))?;
    compare_reply(&expected, &mut actual)?;
    assert_eq!(actual, expected, "{suffix}");

    let after = fs::read(fixture.plan())?;
    let after_rows = fixture.rows(&hub);
    match (tool, expected["ok"].as_bool()) {
        ("apply_plan_review_manifest", Some(true)) => {
            assert_ne!(after, before);
            let mut expected_rows = rows;
            expected_rows[0]["manifest_state"] = json!("applied");
            expected_rows[0]["manifest_digest"] = expected["result"]["manifest_digest"].clone();
            expected_rows[0]["manifest_result"] = expected["result"].clone();
            expected_rows[0]["manifest_payload"] = args["round_result"].clone();
            expected_rows[0]["round_result"] = args["round_result"].clone();
            assert!(after_rows[0]["manifest_applied_at"].is_string());
            expected_rows[0]["manifest_applied_at"] = after_rows[0]["manifest_applied_at"].clone();
            assert_eq!(after_rows, expected_rows, "{suffix}");
        }
        ("apply_plan_handoff_manifest", Some(true)) => {
            assert_ne!(after, before);
            assert_eq!(
                json!(format!("{:x}", Sha256::digest(&after))),
                args["rendered_plan_hash"]
            );
            assert_eq!(after_rows, rows, "{suffix}");
        }
        ("append_plan_changelog_round", Some(true)) => {
            let text = std::str::from_utf8(&before)?.trim_end();
            let prose = args["prose"].as_str().context("recorded prose")?;
            let fence = expected["checkpoint"]
                .as_str()
                .context("expected checkpoint")?;
            assert_eq!(after, format!("{text}\n\n{prose}\n\n{fence}").into_bytes());
            assert_eq!(after_rows, rows, "{suffix}");
        }
        _ => {
            assert_eq!(after, before, "{suffix}");
            assert_eq!(after_rows, rows, "{suffix}");
        }
    }
    hub.harness.teardown();
    Ok(())
}

macro_rules! recording_tests {
    ($($name:ident),+ $(,)?) => {
        $(
            #[test]
            fn $name() -> Result<()> {
                replay_manifest_recording(stringify!($name))
            }
        )+
    };
}

recording_tests!(
    derive_plan_review_manifest_ok,
    derive_plan_review_manifest_refused,
    apply_plan_review_manifest_ok,
    apply_plan_review_manifest_refused,
    derive_plan_handoff_manifest_ok,
    derive_plan_handoff_manifest_refused,
    apply_plan_handoff_manifest_ok,
    apply_plan_handoff_manifest_refused,
    apply_plan_review_repairs_ok,
    apply_plan_review_repairs_refused,
    append_plan_changelog_round_ok,
    append_plan_changelog_round_refused,
    render_plan_changelog_round_ok,
    render_plan_changelog_round_refused,
);

#[test]
fn coordinator_apply_refuses_wrong_foreign_and_unadmitted_callers() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, _, args) = recorded_fixture(&hub, "apply_plan_review_manifest_ok")?;
    let foreign = ReviewFixture::create(&hub)?;
    let original = fs::read(fixture.plan())?;
    let foreign_original = fs::read(foreign.plan())?;
    let rows = fixture.rows(&hub);
    let foreign_rows = foreign.rows(&hub);
    let tool = "apply_plan_review_manifest";
    let mut unadmitted = fixture.context(2);
    unadmitted.caller = None;
    for (caller, code, reason) in [
        (
            fixture.context(1),
            "unauthorized_seat",
            Some("coordinator seat required"),
        ),
        (foreign.context(2), "evidence_not_found", None),
        (
            unadmitted,
            "unauthorized_seat",
            Some("live project session required"),
        ),
    ] {
        let reply = hub
            .runtime
            .block_on(registry.call(SERVER, tool, caller, args.clone()))?;
        assert_eq!(reply["error"], code, "{reply}");
        if let Some(reason) = reason {
            assert_eq!(reply["message"], reason, "{reply}");
        }
        assert_eq!(fs::read(fixture.plan())?, original);
        assert_eq!(fixture.rows(&hub), rows);
        assert_eq!(fs::read(foreign.plan())?, foreign_original);
        assert_eq!(foreign.rows(&hub), foreign_rows);
    }
    let reply = fixture.call(&hub, &registry, 2, tool, args)?;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_ne!(fs::read(fixture.plan())?, original);
    assert_eq!(fixture.rows(&hub)[0]["manifest_state"], "applied");
    hub.harness.teardown();
    Ok(())
}

#[test]
fn handoff_apply_refuses_symlink_file_and_parent() -> Result<()> {
    refuse_symlink_file_and_parent("apply_plan_handoff_manifest", 0)
}

#[test]
fn review_manifest_apply_refuses_symlink_file_and_parent() -> Result<()> {
    refuse_symlink_file_and_parent("apply_plan_review_manifest", 2)
}

#[test]
fn repair_apply_refuses_symlink_file_and_parent() -> Result<()> {
    refuse_symlink_file_and_parent("apply_plan_review_repairs", 1)
}

#[test]
fn changelog_append_refuses_symlink_file_and_parent() -> Result<()> {
    refuse_symlink_file_and_parent("append_plan_changelog_round", 1)
}

fn refuse_symlink_file_and_parent(tool: &str, participant: usize) -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, _, mut args) = recorded_fixture(&hub, &format!("{tool}_ok"))?;
    if tool == "apply_plan_review_repairs" {
        seed_typed_repair_findings(&hub, &fixture, &args);
        args["accepted_finding_ids"] = json!(["F1"]);
    }
    let bytes = fs::read(fixture.plan())?;
    let rows = fixture.rows(&hub);
    let plan = fixture.plan();
    let parent = plan.parent().context("plan directory")?;

    let target = plan.with_extension("original.md");
    fs::rename(&plan, &target)?;
    symlink(&target, &plan)?;
    let reply = fixture.call(&hub, &registry, participant, tool, args.clone())?;
    assert_eq!(reply["error"], "invalid_plan_path", "file link: {reply}");
    assert_eq!(fs::read_link(&plan)?, target);
    assert_eq!(fs::read(&target)?, bytes);
    assert_eq!(fixture.rows(&hub), rows);
    fs::remove_file(&plan)?;
    fs::rename(&target, &plan)?;

    let moved_directory = parent.with_extension("original");
    fs::rename(parent, &moved_directory)?;
    symlink(&moved_directory, parent)?;
    let reply = fixture.call(&hub, &registry, participant, tool, args.clone())?;
    assert_eq!(reply["error"], "invalid_plan_path", "parent link: {reply}");
    assert_eq!(fs::read_link(parent)?, moved_directory);
    assert_eq!(fs::read(&plan)?, bytes);
    assert_eq!(fixture.rows(&hub), rows);
    fs::remove_file(parent)?;
    fs::rename(&moved_directory, parent)?;

    let reply = fixture.call(&hub, &registry, participant, tool, args)?;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_ne!(fs::read(&plan)?, bytes);
    if tool == "apply_plan_review_manifest" {
        assert_eq!(fixture.rows(&hub)[0]["manifest_state"], "applied");
    } else {
        assert_eq!(fixture.rows(&hub), rows);
    }
    hub.harness.teardown();
    Ok(())
}

#[test]
fn handoff_apply_refuses_absolute_path_outside_checkout() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let tool = "apply_plan_handoff_manifest";
    let (fixture, _, args) = recorded_fixture(&hub, "apply_plan_handoff_manifest_ok")?;
    let plan = fixture.plan();
    let bytes = fs::read(&plan)?;
    let rows = fixture.rows(&hub);
    let outside_dir = tempfile::tempdir_in(hub.harness.gobby_home())?;
    let outside = outside_dir.path().canonicalize()?.join(FILE);
    assert!(!outside.starts_with(fixture.checkout.root()));
    fs::create_dir_all(outside.parent().context("outside plan directory")?)?;
    fs::write(&outside, &bytes)?;
    let mut escaped_args = args.clone();
    escaped_args["plan_path"] = json!(outside);

    let reply = fixture.call(&hub, &registry, 0, tool, escaped_args)?;
    assert_eq!(reply["error"], "invalid_plan_path", "{reply}");
    assert_eq!(fs::read(&outside)?, bytes);
    assert_eq!(fs::read(&plan)?, bytes);
    assert_eq!(fixture.rows(&hub), rows);

    let reply = fixture.call(&hub, &registry, 0, tool, args)?;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_ne!(fs::read(&plan)?, bytes);
    assert_eq!(fs::read(&outside)?, bytes);
    assert_eq!(fixture.rows(&hub), rows);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn append_refuses_invalid_prose_and_accepts_the_recorded_prose() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, _, args) = recorded_fixture(&hub, "append_plan_changelog_round_ok")?;
    let bytes = fs::read(fixture.plan())?;
    let rows = fixture.rows(&hub);
    let tool = "append_plan_changelog_round";
    let mut invalid = args.clone();
    invalid["prose"] = json!(" \n ");
    let reply = fixture.call(&hub, &registry, 1, tool, invalid)?;
    assert_eq!(reply["error"], "invalid_round_entry", "{reply}");
    assert_eq!(fs::read(fixture.plan())?, bytes);
    assert_eq!(fixture.rows(&hub), rows);

    let reply = fixture.call(&hub, &registry, 1, tool, args.clone())?;
    assert_eq!(reply["applied"], true, "{reply}");
    let written = fs::read(fixture.plan())?;
    assert_ne!(written, bytes);
    let replay = fixture.call(&hub, &registry, 1, tool, args)?;
    assert_eq!(replay["applied"], false, "{replay}");
    assert_eq!(replay["checkpoint"], reply["checkpoint"]);
    assert_eq!(fs::read(fixture.plan())?, written);
    assert_eq!(fixture.rows(&hub), rows);
    hub.harness.teardown();
    Ok(())
}

fn seed_typed_repair_findings(hub: &Hub, fixture: &ReviewFixture, args: &Value) {
    let mut result = fixture.rows(hub)[0]["round_result"].clone();
    let finding = |id, section, artifact| {
        json!({
            "finding_id": id,
            "section_id": section,
            "check_key": "targets-complete",
            "severity": "blocking",
            "category": "traceability",
            "location": "Targets",
            "description": "A target is missing.",
            "fix": "Add the target.",
            "prevention": "Sweep targets.",
            "repairs": [{"kind": "add_targets", "section_id": section, "entries": [artifact]}]
        })
    };
    result["findings"] = json!([
        finding("F1", "1.1", "`docs/second.md`"),
        finding("F2", "9.9", "`docs/missing-section.md`")
    ]);
    hub.harness.execute(
        "UPDATE plan_review_evidence SET round_result = $2::text::jsonb
         WHERE evidence_id = $1::text::uuid",
        &[&args["evidence_id"].as_str().unwrap(), &result.to_string()],
    );
}

#[test]
fn repairs_validate_the_entire_set_before_editing_and_retry_cleanly() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, _, mut args) = recorded_fixture(&hub, "apply_plan_review_repairs_ok")?;
    seed_typed_repair_findings(&hub, &fixture, &args);
    let original = fs::read(fixture.plan())?;
    let rows = fixture.rows(&hub);
    let tool = "apply_plan_review_repairs";
    args["accepted_finding_ids"] = json!(["F1", "F2"]);
    let invalid = fixture.call(&hub, &registry, 1, tool, args.clone())?;
    assert_eq!(invalid["error"], "repair_section_missing", "{invalid}");
    assert_eq!(fs::read(fixture.plan())?, original);
    assert_eq!(fixture.rows(&hub), rows);
    args["accepted_finding_ids"] = json!(["F1"]);
    let denied = fixture.call(&hub, &registry, 2, tool, args.clone())?;
    assert_eq!(denied["error"], "unauthorized_seat", "{denied}");
    assert_eq!(denied["message"], "writer seat required");
    assert_eq!(fs::read(fixture.plan())?, original);
    assert_eq!(fixture.rows(&hub), rows);

    let applied = fixture.call(&hub, &registry, 1, tool, args.clone())?;
    assert_eq!(applied["changed"], true, "{applied}");
    let updated = fs::read_to_string(fixture.plan())?;
    assert_eq!(updated.matches("`docs/second.md`").count(), 1);
    assert!(!updated.contains("docs/missing-section.md"));
    assert!(!fixture.checkout.root().join("docs/second.md").exists());
    let retry = fixture.call(&hub, &registry, 1, tool, args)?;
    assert_eq!(retry["changed"], false, "{retry}");
    assert_eq!(fs::read_to_string(fixture.plan())?, updated);
    assert_eq!(fixture.rows(&hub), rows);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn repairs_refuse_unbound_manual_evidence() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, _, mut args) = recorded_fixture(&hub, "apply_plan_review_repairs_ok")?;
    seed_typed_repair_findings(&hub, &fixture, &args);
    hub.harness.execute(
        "UPDATE plan_review_evidence AS evidence
         SET session_id = NULL, static_writer_session_id = NULL,
             static_coordinator_session_id = NULL, stage = 'review', task_id = (
             SELECT id FROM tasks WHERE project_id = evidence.project_id AND seq_num = 1
         ) WHERE evidence_id = $1::text::uuid",
        &[&args["evidence_id"].as_str().context("evidence id")?],
    );
    let path = fixture.plan();
    let before = fs::read(&path)?;
    let rows = fixture.rows(&hub);
    args["accepted_finding_ids"] = json!(["F1"]);
    let reply = fixture.call(&hub, &registry, 1, "apply_plan_review_repairs", args)?;
    assert_eq!(reply["error"], "binding_pending", "{reply}");
    assert_eq!(reply["retryable"], true, "{reply}");
    assert_eq!(fs::read(&path)?, before);
    assert_eq!(fixture.rows(&hub), rows);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn acceptance_repair_preserves_lettered_item_indent_and_separator() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, _, mut args) = recorded_fixture(&hub, "apply_plan_review_repairs_ok")?;
    seed_typed_repair_findings(&hub, &fixture, &args);
    let repairs = json!([{
        "kind": "add_acceptance", "section_id": "1.1",
        "items": [{"prose": "More docs exist", "artifact": "file: `docs/second.md`"}]
    }]);
    hub.harness.execute(
        "UPDATE plan_review_evidence
         SET round_result = jsonb_set(round_result, '{findings,0,repairs}', $2::text::jsonb)
         WHERE evidence_id = $1::text::uuid",
        &[
            &args["evidence_id"].as_str().context("evidence id")?,
            &repairs.to_string(),
        ],
    );
    let path = fixture.plan();
    let original = fs::read_to_string(&path)?;
    let styled = original.replace("- 1.1.1 — Docs exist.", "  - 1.1.A1.1 — Docs exist.");
    assert_ne!(styled, original);
    fs::write(&path, &styled)?;
    let rows = fixture.rows(&hub);
    args["accepted_finding_ids"] = json!(["F1"]);
    let reply = fixture.call(&hub, &registry, 1, "apply_plan_review_repairs", args)?;
    assert_eq!(reply["changed"], true, "{reply}");
    assert_eq!(
        fs::read_to_string(&path)?,
        styled.replace(
            "file: `docs/synthetic.md`\n\n## V1",
            "file: `docs/synthetic.md`\n  - 1.1.2 — More docs exist. file: `docs/second.md`.\n\n## V1",
        ),
    );
    assert_eq!(fixture.rows(&hub), rows);
    hub.harness.teardown();
    Ok(())
}

fn seed_pending(hub: &Hub, fixture: &ReviewFixture, args: &Value, expected: &Value) -> Result<()> {
    let path = fixture.plan();
    let original = fs::read(&path)?;
    let entries = args["round_result"]["manifest_entries"]
        .as_array()
        .context("recorded manifest entries")?;
    let rendered = gobby_plans::review::render_manifest(&path, &original, entries)?;
    let pending = json!({
        "source_plan_hash": format!("{:x}", Sha256::digest(&original)),
        "rendered_plan_hash": format!("{:x}", Sha256::digest(&rendered))
    });
    hub.harness.execute(
        "UPDATE plan_review_evidence SET manifest_state = 'pending',
            manifest_digest = $2, round_result = $3::text::jsonb, manifest_payload = $3::text::jsonb,
            manifest_result = $4::text::jsonb
         WHERE evidence_id = $1::text::uuid",
        &[
            &args["evidence_id"].as_str().unwrap(),
            &expected["manifest_digest"].as_str().unwrap(),
            &args["round_result"].to_string(),
            &pending.to_string(),
        ],
    );
    Ok(())
}

fn pending_with_reviewed_drift(hub: &Hub) -> Result<(ReviewFixture, Value, Vec<Value>, String)> {
    let (fixture, case, args) = recorded_fixture(hub, "apply_plan_review_manifest_ok")?;
    seed_pending(hub, &fixture, &args, &case["response"]["result"]["result"])?;
    let original = fs::read_to_string(fixture.plan())?;
    let divergent = original.replacen("Body.", "Concurrent writer.", 1);
    assert_ne!(original, divergent);
    fs::write(fixture.plan(), &divergent)?;
    let pending = fixture.rows(hub);
    Ok((fixture, args, pending, divergent))
}

#[test]
fn pending_apply_revokes_intent_after_reviewed_drift() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, args, mut expected_rows, divergent) = pending_with_reviewed_drift(&hub)?;
    let tool = "apply_plan_review_manifest";
    let stale = fixture.call(&hub, &registry, 2, tool, args.clone())?;
    assert_eq!(stale["error"], "stale_plan_evidence", "{stale}");
    assert_eq!(fs::read_to_string(fixture.plan())?, divergent);
    expected_rows[0]["manifest_state"] = json!("revoked");
    expected_rows[0]["round_result"] = Value::Null;
    assert_eq!(fixture.rows(&hub), expected_rows);
    let retry = fixture.call(&hub, &registry, 2, tool, args)?;
    assert_eq!(retry["error"], "manifest_revoked", "{retry}");
    assert_eq!(fs::read_to_string(fixture.plan())?, divergent);
    assert_eq!(fixture.rows(&hub), expected_rows);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn pending_apply_wrong_caller_cannot_revoke_intent_after_reviewed_drift() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, args, pending, divergent) = pending_with_reviewed_drift(&hub)?;
    let denied = fixture.call(&hub, &registry, 1, "apply_plan_review_manifest", args)?;
    assert_eq!(denied["error"], "unauthorized_seat", "{denied}");
    assert_eq!(fs::read_to_string(fixture.plan())?, divergent);
    assert_eq!(fixture.rows(&hub), pending);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn pending_apply_lost_lease_cannot_revoke_intent_after_reviewed_drift() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, true)?;
    let (fixture, args, pending, divergent) = pending_with_reviewed_drift(&hub)?;
    let denied = fixture.call(&hub, &registry, 2, "apply_plan_review_manifest", args)?;
    assert_eq!(denied["error"], "review_evidence_failed", "{denied}");
    assert_eq!(fs::read_to_string(fixture.plan())?, divergent);
    assert_eq!(fixture.rows(&hub), pending);
    hub.harness.teardown();
    Ok(())
}

fn with_v1_note(plan: &str) -> String {
    const NOTE: &str =
        "\n\n## V1 Verification\n`kind: verification`\n\nConcurrent changelog note.\n";
    match plan.split_once("\n\n## M1 ") {
        Some((body, manifest)) => format!("{body}{NOTE}\n## M1 {manifest}"),
        None => format!("{plan}{}", NOTE.trim_start_matches('\n')),
    }
}

#[test]
fn pending_apply_commits_rebound_hashes_for_v1_only_drift() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, case, args) = recorded_fixture(&hub, "apply_plan_review_manifest_ok")?;
    let tool = "apply_plan_review_manifest";
    seed_pending(&hub, &fixture, &args, &case["response"]["result"]["result"])?;
    let path = fixture.plan();
    let changed = with_v1_note(&fs::read_to_string(&path)?);
    fs::write(&path, &changed)?;
    let entries = args["round_result"]["manifest_entries"]
        .as_array()
        .context("recorded manifest entries")?;
    let rendered = gobby_plans::review::render_manifest(&path, changed.as_bytes(), entries)?;
    hub.harness.execute(
        "CREATE FUNCTION fixture_interrupt_rebound_manifest() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'fixture interrupted rebound manifest completion'; END;
         $$",
        &[],
    );
    hub.harness.execute(
        "CREATE CONSTRAINT TRIGGER fixture_interrupt_rebound_manifest AFTER UPDATE
         ON plan_review_evidence DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         WHEN (NEW.manifest_state = 'applied') EXECUTE FUNCTION fixture_interrupt_rebound_manifest()",
        &[],
    );
    let interrupted = fixture.call(&hub, &registry, 2, tool, args.clone())?;
    assert_eq!(
        interrupted["error"], "review_evidence_failed",
        "{interrupted}"
    );
    let rows = fixture.rows(&hub);
    assert_eq!(rows[0]["manifest_state"], "pending");
    assert_eq!(
        rows[0]["manifest_result"],
        json!({
            "source_plan_hash": format!("{:x}", Sha256::digest(changed.as_bytes())),
            "rendered_plan_hash": format!("{:x}", Sha256::digest(&rendered)),
        })
    );
    assert_eq!(fs::read(&path)?, rendered);
    hub.harness.execute(
        "DROP TRIGGER fixture_interrupt_rebound_manifest ON plan_review_evidence",
        &[],
    );
    let inode = fs::metadata(&path)?.ino();
    let applied = fixture.call(&hub, &registry, 2, tool, args)?;
    assert_eq!(applied, case["response"]["result"]);
    assert_eq!(fixture.rows(&hub)[0]["manifest_state"], "applied");
    assert_eq!(fs::read(&path)?, rendered);
    assert_eq!(fs::metadata(&path)?.ino(), inode);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn pending_apply_recovers_v1_edit_after_rename_before_completion() -> Result<()> {
    use std::time::{Duration, Instant};

    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, case, args) = recorded_fixture(&hub, "apply_plan_review_manifest_ok")?;
    let tool = "apply_plan_review_manifest";
    let path = fixture.plan();
    let source = fs::read_to_string(&path)?;
    fs::write(&path, with_v1_note(&source))?;
    hub.harness.execute(
        "CREATE FUNCTION fixture_wait_after_manifest_rename() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             PERFORM pg_advisory_xact_lock(27396);
             RAISE EXCEPTION 'fixture interrupted completion after V1 edit';
           END;
         $$",
        &[],
    );
    hub.harness.execute(
        "CREATE CONSTRAINT TRIGGER fixture_wait_after_manifest_rename AFTER UPDATE
         ON plan_review_evidence DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         WHEN (NEW.manifest_state = 'applied') EXECUTE FUNCTION fixture_wait_after_manifest_rename()",
        &[],
    );
    let mut blocker = postgres::Client::connect(hub.harness.database_url(), postgres::NoTls)?;
    blocker.query_one("SELECT pg_advisory_lock(27396)", &[])?;
    let writer_path = path.clone();
    let (interrupted, writer) = hub.runtime.block_on(async {
        let writer = tokio::task::spawn_blocking(move || -> Result<String> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let blocked: bool = blocker
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory'
                         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                         AND classid = 0 AND objid = 27396 AND objsubid = 1 AND NOT granted)",
                        &[],
                    )?
                    .get(0);
                if blocked {
                    let published = fs::read_to_string(&writer_path)?;
                    anyhow::ensure!(published.contains("## M1 Task Manifest"), "rename must precede the edit");
                    let (before, after) = published
                        .split_once("Concurrent changelog note.")
                        .context("published V1 note")?;
                    let changed = format!("{before}Updated changelog note.{after}");
                    fs::write(writer_path, &changed)?;
                    return Ok(changed);
                }
                anyhow::ensure!(Instant::now() < deadline, "candidate did not reach completion barrier");
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        tokio::join!(
            registry.call(SERVER, tool, fixture.context(2), args.clone()),
            writer
        )
    });
    let interrupted = interrupted?;
    let changed = writer??;
    assert_eq!(
        interrupted["error"], "review_evidence_failed",
        "{interrupted}"
    );
    assert_eq!(fixture.rows(&hub)[0]["manifest_state"], "pending");
    assert_eq!(fs::read_to_string(&path)?, changed);
    let inode = fs::metadata(&path)?.ino();
    hub.harness.execute(
        "DROP TRIGGER fixture_wait_after_manifest_rename ON plan_review_evidence",
        &[],
    );
    let recovered = fixture.call(&hub, &registry, 2, tool, args)?;
    assert_eq!(recovered, case["response"]["result"]);
    assert_eq!(fixture.rows(&hub)[0]["manifest_state"], "applied");
    assert_eq!(fs::read_to_string(&path)?, changed);
    assert_eq!(fs::metadata(&path)?.ino(), inode);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn failed_manifest_commit_recovers_published_bytes_exactly_once() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, case, args) = recorded_fixture(&hub, "apply_plan_review_manifest_ok")?;
    let tool = "apply_plan_review_manifest";
    let original = fs::read(fixture.plan())?;
    hub.harness.execute(
        "CREATE FUNCTION fixture_reject_manifest_commit() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'fixture rejected applied manifest commit'; END;
         $$",
        &[],
    );
    hub.harness.execute(
        "CREATE CONSTRAINT TRIGGER fixture_reject_manifest_commit AFTER UPDATE
         ON plan_review_evidence DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
         WHEN (NEW.manifest_state = 'applied') EXECUTE FUNCTION fixture_reject_manifest_commit()",
        &[],
    );
    let interrupted = fixture.call(&hub, &registry, 2, tool, args.clone())?;
    assert_eq!(
        interrupted["error"], "review_evidence_failed",
        "{interrupted}"
    );
    assert_eq!(fixture.rows(&hub)[0]["manifest_state"], "pending");
    let published = fs::read(fixture.plan())?;
    let pending = &fixture.rows(&hub)[0]["manifest_result"];
    assert_eq!(
        pending["source_plan_hash"],
        format!("{:x}", Sha256::digest(&original))
    );
    assert_eq!(
        pending["rendered_plan_hash"],
        format!("{:x}", Sha256::digest(&published))
    );
    let inode = fs::metadata(fixture.plan())?.ino();
    assert_ne!(published, original, "fault must occur after replacement");
    hub.harness.execute(
        "DROP TRIGGER fixture_reject_manifest_commit ON plan_review_evidence",
        &[],
    );

    let recovered = fixture.call(&hub, &registry, 2, tool, args.clone())?;
    assert_eq!(recovered, case["response"]["result"]);
    assert_eq!(fs::read(fixture.plan())?, published);
    let completed = fixture.rows(&hub);
    assert_eq!(completed[0]["manifest_state"], "applied");
    assert_eq!(fixture.call(&hub, &registry, 2, tool, args)?, recovered);
    assert_eq!(fixture.rows(&hub), completed);
    assert_eq!(fs::read(fixture.plan())?, published);
    assert_eq!(fs::metadata(fixture.plan())?.ino(), inode);
    hub.harness.teardown();
    Ok(())
}

#[test]
fn source_modified_between_validation_and_publication_survives() -> Result<()> {
    use std::time::{Duration, Instant};

    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, _, args) = recorded_fixture(&hub, "apply_plan_review_manifest_ok")?;
    let tool = "apply_plan_review_manifest";
    let path = fixture.plan();
    let original = fs::read(&path)?;
    let competing = std::str::from_utf8(&original)?.replacen("Body.", "Concurrent writer.", 1);
    let rows = fixture.rows(&hub);
    hub.harness.execute(
        "CREATE FUNCTION fixture_wait_before_manifest_publication() RETURNS trigger
         LANGUAGE plpgsql AS $$
           BEGIN PERFORM pg_advisory_xact_lock(27396); RETURN NEW; END;
         $$",
        &[],
    );
    hub.harness.execute(
        "CREATE TRIGGER fixture_wait_before_manifest_publication BEFORE UPDATE
         ON plan_review_evidence FOR EACH ROW WHEN (NEW.manifest_state = 'pending')
         EXECUTE FUNCTION fixture_wait_before_manifest_publication()",
        &[],
    );

    let mut blocker = postgres::Client::connect(hub.harness.database_url(), postgres::NoTls)?;
    blocker.query_one("SELECT pg_advisory_lock(27396)", &[])?;
    let competing_write = competing.clone();
    let writer_path = path.clone();
    let (reply, writer) = hub.runtime.block_on(async {
        let writer = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let blocked: bool = blocker
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory'
                         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                         AND classid = 0 AND objid = 27396 AND objsubid = 1 AND NOT granted)",
                        &[],
                    )?
                    .get(0);
                if blocked {
                    fs::write(writer_path, competing_write)?;
                    return Ok(()); // Dropping the controlling connection releases the lock.
                }
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "candidate never reached publication barrier"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        tokio::join!(
            registry.call(SERVER, tool, fixture.context(2), args.clone()),
            writer
        )
    });
    let reply = reply?;
    writer??;
    assert_eq!(reply["error"], "stale_plan_evidence", "{reply}");
    assert_eq!(fs::read_to_string(&path)?, competing);
    assert_eq!(fixture.rows(&hub), rows);

    hub.harness.execute(
        "DROP TRIGGER fixture_wait_before_manifest_publication ON plan_review_evidence",
        &[],
    );
    fs::write(&path, &original)?;
    let applied = fixture.call(&hub, &registry, 2, tool, args)?;
    assert_eq!(applied["ok"], true, "{applied}");
    assert_ne!(fs::read(&path)?, original);
    assert_eq!(fixture.rows(&hub)[0]["manifest_state"], "applied");
    hub.harness.teardown();
    Ok(())
}

#[test]
fn concurrent_manifest_apply_completes_the_evidence_once() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, case, args) = recorded_fixture(&hub, "apply_plan_review_manifest_ok")?;
    let original = fs::read(fixture.plan())?;
    hub.harness
        .execute("CREATE TABLE fixture_manifest_publications (id uuid)", &[]);
    hub.harness.execute(
        "CREATE FUNCTION fixture_count_manifest_publications() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN INSERT INTO fixture_manifest_publications VALUES (NEW.evidence_id); RETURN NEW; END;
         $$",
        &[],
    );
    hub.harness.execute(
        "CREATE TRIGGER fixture_count_manifest_publications AFTER UPDATE ON plan_review_evidence
         FOR EACH ROW WHEN (NEW.manifest_state = 'applied')
         EXECUTE FUNCTION fixture_count_manifest_publications()",
        &[],
    );
    let tool = "apply_plan_review_manifest";
    let (left, right) = hub.runtime.block_on(async {
        tokio::join!(
            registry.call(SERVER, tool, fixture.context(2), args.clone()),
            registry.call(SERVER, tool, fixture.context(2), args)
        )
    });
    assert_eq!(left?, case["response"]["result"]);
    assert_eq!(right?, case["response"]["result"]);
    assert_ne!(fs::read(fixture.plan())?, original);
    assert_eq!(fixture.rows(&hub)[0]["manifest_state"], "applied");
    assert_eq!(
        hub.harness
            .query("SELECT id FROM fixture_manifest_publications", &[])
            .len(),
        1
    );
    hub.harness.teardown();
    Ok(())
}

#[test]
fn handoff_apply_retry_recognizes_published_bytes() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let (fixture, case, args) = recorded_fixture(&hub, "apply_plan_handoff_manifest_ok")?;
    let original = fs::read(fixture.plan())?;
    let rows = fixture.rows(&hub);
    let tool = "apply_plan_handoff_manifest";
    let first = fixture.call(&hub, &registry, 0, tool, args.clone())?;
    assert_eq!(first, case["response"]["result"]);
    let written = fs::read(fixture.plan())?;
    let inode = fs::metadata(fixture.plan())?.ino();
    assert_ne!(written, original);

    // A fresh registry has no transient result from the first call.
    let restarted = hub.registry(2, false)?;
    let replay = fixture.call(&hub, &restarted, 0, tool, args)?;
    assert_eq!(replay["ok"], true, "{replay}");
    assert_eq!(replay["result"]["idempotent"], true, "{replay}");
    assert_eq!(
        replay["result"]["rendered_plan_hash"],
        first["result"]["rendered_plan_hash"]
    );
    assert_eq!(replay["result"]["applied"], false);
    assert_eq!(fs::read(fixture.plan())?, written);
    assert_eq!(fs::metadata(fixture.plan())?.ino(), inode);
    assert_eq!(fixture.rows(&hub), rows);
    hub.harness.teardown();
    Ok(())
}
