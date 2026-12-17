use anyhow::Result;
use gobby_core::admission::{Admission, Caller};
use gobby_tasks::operator_list::{authorize, list, resolve_prefix};
use gobby_tasks::query::{ListFilters, list_tasks_snapshot};

use super::support::{CHILD, FOREIGN, PROJECT, ROOT, with_database};

#[test]
fn operator_reads_require_operator_admission() {
    let credential = Caller::ApiKey {
        user_id: "test-user".into(),
        machine_id: "test-machine".into(),
        key_id: "test-key".into(),
    };
    assert!(authorize(&Admission::Admitted(credential)).is_ok());
    assert!(authorize(&Admission::Admitted(Caller::BreakGlass)).is_ok());
    let browser = Caller::Browser {
        user_id: "test-user".into(),
    };
    assert!(authorize(&Admission::Admitted(browser)).is_err());
    assert!(authorize(&Admission::Unauthenticated).is_err());
}

#[test]
fn operator_snapshot_uses_full_rows_and_separate_ancestors() -> Result<()> {
    with_database(async |mut client| {
        let filters = ListFilters {
            project: Some(PROJECT),
            title_contains: Some("child"),
            ..ListFilters::default()
        };
        let canonical = list_tasks_snapshot(&mut client, &filters, 50, 0).await?;
        let want = canonical
            .rows
            .into_iter()
            .map(|(full, _)| full)
            .collect::<Vec<_>>();
        assert_eq!(want[0]["id"], CHILD);
        let snapshot = list(&mut client, &filters, 50, true).await?;
        assert_eq!(
            snapshot.rows, want,
            "project-scoped full rows must match the canonical snapshot"
        );
        assert_eq!(snapshot.ancestors.len(), 1);
        assert_eq!(snapshot.ancestors[0]["id"], ROOT);
        assert!(
            list(&mut client, &filters, 50, false)
                .await?
                .ancestors
                .is_empty()
        );
        Ok(())
    })
}

#[test]
fn operator_prefix_lookup_counts_all_literal_matches() -> Result<()> {
    with_database(async |client| {
        const DISTINCT: &str = "cafe1234-0000-4000-a000-000000000001";
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, priority, seq_num, path_cache,
                                   created_at, updated_at)
             SELECT $1::text::uuid, project_id, 'Synthetic prefix match', 2, 2, '2',
                    created_at, updated_at
             FROM tasks WHERE id = $2::text::uuid",
                &[&DISTINCT, &FOREIGN],
            )
            .await?;
        let single = resolve_prefix(&client, "cafe1234").await?;
        assert_eq!(single.count, 1);
        assert_eq!(single.matches[0]["id"], DISTINCT);
        let ambiguous = resolve_prefix(&client, "20000000-").await?;
        assert_eq!(ambiguous.count, 6);
        assert_eq!(ambiguous.matches.len(), 5);
        assert!(ambiguous.matches.iter().all(|row| row["title"].is_string()));
        for prefix in ["", "%", "20000000_", "99999999-"] {
            let missing = resolve_prefix(&client, prefix).await?;
            assert_eq!(missing.count, 0);
            assert!(missing.matches.is_empty());
        }
        Ok(())
    })
}
