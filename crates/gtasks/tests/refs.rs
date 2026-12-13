use anyhow::Result;
use gobby_tasks::{
    refs::{ScopedRefResolution as Resolution, resolve_scoped_ref, resolve_task_reference},
    task_projections,
};
use serde_json::json;

mod support;
use support::{CHILD, FOREIGN, PROJECT, ROOT, with_database};

#[test]
fn row_projections_match_python() -> Result<()> {
    with_database(async |client| {
        let row = client
            .query_one("SELECT * FROM tasks WHERE id = $1::text::uuid", &[&CHILD])
            .await?;
        let (full, brief) = task_projections(&row)?;
        for projection in [&full, &brief] {
            assert_eq!(projection["id"], CHILD);
            assert_eq!(projection["ref"], "#2");
            assert_eq!(projection["parent_task_id"], ROOT);
            assert_eq!(projection["title"], "child");
            assert_eq!(projection["state"]["name"], "open");
            assert_eq!(projection["state"]["is_blocked"], false);
            assert_eq!(projection["priority"], 1);
            assert_eq!(projection["category"], json!(null));
            assert_eq!(projection["path_cache"], "1.2");
        }
        assert_eq!(full["project_id"], PROJECT);
        assert!(
            full.as_object()
                .is_some_and(|values| values.contains_key("description"))
        );
        assert!(brief.get("description").is_none());
        assert!(brief.get("project_id").is_none());
        Ok(())
    })
}

#[test]
fn reference_resolution_matches_python() -> Result<()> {
    with_database(async |client| {
        for reference in ["#2", "2", "1.2", CHILD] {
            assert_eq!(
                resolve_task_reference(&client, reference, PROJECT).await?,
                Resolution::Found(CHILD.to_owned()),
                "{reference}",
            );
        }
        assert_eq!(
            resolve_task_reference(&client, FOREIGN, PROJECT).await?,
            Resolution::OutsideProject,
        );
        assert_eq!(
            resolve_task_reference(&client, "#99", PROJECT).await?,
            Resolution::NotFound,
        );
        Ok(())
    })
}

#[test]
fn scoped_ref_preserves_eligible_candidates_and_failure_distinctions() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Candidate {
        id: u8,
        project: &'static str,
    }
    let first = Candidate {
        id: 1,
        project: "local",
    };
    let second = Candidate {
        id: 2,
        project: "local",
    };
    let other = Candidate {
        id: 3,
        project: "foreign",
    };
    fn project_of(candidate: &Candidate) -> &str {
        candidate.project
    }
    assert_eq!(
        resolve_scoped_ref([], Some("local"), project_of),
        Resolution::NotFound
    );
    assert_eq!(
        resolve_scoped_ref([other], Some("local"), project_of),
        Resolution::OutsideProject
    );
    assert_eq!(
        resolve_scoped_ref([other, first], Some("local"), project_of),
        Resolution::Found(first)
    );
    assert_eq!(
        resolve_scoped_ref([second, other, first], Some("local"), project_of),
        Resolution::Ambiguous(vec![second, first]),
    );
    assert_eq!(
        resolve_scoped_ref([other, first], None, project_of),
        Resolution::Ambiguous(vec![other, first])
    );
}

#[test]
fn qualified_task_reference_resolves_in_scope() -> Result<()> {
    with_database(async |client| {
        assert_eq!(
            resolve_task_reference(&client, "seed-primary#2", PROJECT).await?,
            Resolution::Found(CHILD.to_owned()),
        );
        Ok(())
    })
}

#[test]
fn qualified_task_reference_refuses_foreign_scope() -> Result<()> {
    with_database(async |client| {
        assert_eq!(
            resolve_task_reference(&client, "seed-other#2", PROJECT).await?,
            Resolution::OutsideProject,
        );
        Ok(())
    })
}
