use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::Duration;

use anyhow::Result;
use gobby_agents::completion_wait::CompletionWaiter;

use super::{
    FIRST, Fixture, MACHINE, ORIGINAL, OTHER_PROJECT, PLAN_PATH, PROJECT, fixture, pool, runtime,
    seed_checkout, start_request,
};

fn assert_no_admission(fixture: &Fixture) {
    assert!(
        fixture
            .query("SELECT id FROM expansion_runs", &[])
            .is_empty()
    );
    assert!(
        fixture
            .query("SELECT completion_id FROM completion_subscribers", &[])
            .is_empty()
    );
}

#[test]
fn symlink_refuses_start_before_creating_a_run() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let original_path = checkout.path().join(PLAN_PATH);
    let external = tempfile::tempdir()?;
    let target = external.path().join("plan.md");
    fs::rename(&original_path, &target)?;
    symlink(&target, &original_path)?;
    let (runtime, _) = runtime(&pool(&fixture), &Default::default());

    let error = fixture
        .run(runtime.start(FIRST, start_request(Some(PLAN_PATH), false)))
        .err()
        .expect("a symlinked plan must refuse start");

    assert_eq!(error.to_string(), "Plan file path contains a symlink");
    assert_no_admission(&fixture);
    assert!(fs::symlink_metadata(original_path)?.is_symlink());
    assert_eq!(fs::read_to_string(target)?, ORIGINAL);
    Ok(())
}

#[test]
fn symlinked_plan_folder_refuses_start_before_creating_a_run() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let plans = checkout.path().join(".gobby/plans");
    let external = tempfile::tempdir()?;
    let target = external.path().join("plans");
    fs::rename(&plans, &target)?;
    symlink(&target, &plans)?;
    let (runtime, _) = runtime(&pool(&fixture), &Default::default());

    let error = fixture
        .run(runtime.start(FIRST, start_request(Some(PLAN_PATH), false)))
        .err()
        .expect("a symlinked plan directory must refuse start");

    assert_eq!(error.to_string(), "Plan file path contains a symlink");
    assert_no_admission(&fixture);
    assert!(fs::symlink_metadata(plans)?.is_symlink());
    assert_eq!(
        fs::read_to_string(target.join("task-1-synthetic.md"))?,
        ORIGINAL
    );
    Ok(())
}

#[test]
fn absolute_paths_outside_the_callers_registered_checkouts_refuse_start() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let foreign = tempfile::tempdir()?;
    let unregistered = tempfile::tempdir()?;
    let foreign_root = foreign.path().canonicalize()?;
    fixture.query(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1, $2, $3)",
        &[
            &MACHINE,
            &OTHER_PROJECT,
            &foreign_root.to_str().expect("fixture root is UTF-8"),
        ],
    );
    let (runtime, _) = runtime(&pool(&fixture), &Default::default());

    for root in [foreign_root, unregistered.path().canonicalize()?] {
        let plan = root.join(PLAN_PATH);
        fs::create_dir_all(plan.parent().expect("fixture plan has a parent"))?;
        fs::write(&plan, ORIGINAL)?;
        let error = fixture
            .run(runtime.start(FIRST, start_request(plan.to_str(), false)))
            .err()
            .expect("a plan outside registered project checkouts must refuse start");

        assert_eq!(
            error.to_string(),
            "Plan file is outside the project plan folder"
        );
        assert_no_admission(&fixture);
        assert_eq!(fs::read_to_string(plan)?, ORIGINAL);
    }
    Ok(())
}

#[test]
fn pending_metadata_recovery_refuses_start_before_creating_a_run() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let journal = checkout.path().join(".gobby/.project-update-recovery");
    fs::create_dir(&journal)?;
    fs::set_permissions(&journal, fs::Permissions::from_mode(0o700))?;
    let pending = journal.join("fixture.pending");
    fs::write(&pending, b"pending")?;
    let (runtime, _) = runtime(&pool(&fixture), &Default::default());

    let error = fixture
        .run(runtime.start(FIRST, start_request(Some(PLAN_PATH), false)))
        .err()
        .expect("pending project metadata recovery must refuse start");

    assert_eq!(error.to_string(), "Project metadata recovery is pending");
    assert_no_admission(&fixture);
    assert_eq!(fs::read(&pending)?, b"pending");
    assert_eq!(
        fs::read_to_string(checkout.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    Ok(())
}

#[test]
fn registered_absolute_plan_pins_selected_checkout_and_stores_relative() -> Result<()> {
    let fixture = fixture();
    let checkout = tempfile::tempdir()?;
    seed_checkout(&fixture, checkout.path())?;
    let selected = tempfile::tempdir()?;
    let caller = tempfile::tempdir()?;
    let selected_root = selected.path().canonicalize()?;
    let caller_root = caller.path().canonicalize()?;
    for root in [&selected_root, &caller_root] {
        let plan = root.join(PLAN_PATH);
        fs::create_dir_all(plan.parent().expect("fixture plan has a parent"))?;
        fs::copy(
            checkout.path().join(".gobby/project.json"),
            root.join(".gobby/project.json"),
        )?;
        fs::write(plan, ORIGINAL)?;
        let overlay_path = root.to_str().expect("fixture root is UTF-8");
        fixture.query(
            "INSERT INTO worktrees (id, project_id, machine_id, worktree_path)
             VALUES ($1, $2, $3, $4)",
            &[&uuid::Uuid::new_v4(), &PROJECT, &MACHINE, &overlay_path],
        );
    }
    fixture.query(
        "UPDATE sessions SET workspace_path = $1 WHERE id = $2",
        &[
            &caller_root.to_str().expect("fixture root is UTF-8"),
            &FIRST,
        ],
    );
    let input = selected_root.join(PLAN_PATH);
    let pool = pool(&fixture);
    let waiter = std::sync::Arc::new(CompletionWaiter::default());
    let (runtime, _) = runtime(&pool, &waiter);
    let reads = super::CompletionReads::native(pool);

    fixture.run(async {
        let run = runtime
            .start(FIRST, start_request(input.to_str(), false))
            .await?;
        assert_eq!(run.plan_file.as_deref(), Some(PLAN_PATH));
        let settled = waiter
            .wait(run.id, Some(Duration::from_secs(10)), &reads)
            .await
            .expect("the selected checkout's plan must compile");
        assert_eq!(settled["status"], "compiled");
        Ok::<_, anyhow::Error>(())
    })?;
    let rows = fixture.query("SELECT plan_file FROM expansion_runs", &[]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, &str>(0), PLAN_PATH);
    assert!(fs::read_to_string(input)?.contains("## M1 Task Manifest"));
    assert_eq!(fs::read_to_string(caller_root.join(PLAN_PATH))?, ORIGINAL);
    assert_eq!(
        fs::read_to_string(checkout.path().join(PLAN_PATH))?,
        ORIGINAL
    );
    Ok(())
}
