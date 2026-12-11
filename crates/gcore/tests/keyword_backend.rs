use gobby_core::search::keyword::{
    Bind, Filter, FittedIndex, Statement, TableSpec, normalize_scores, render, table_for_alias,
};

const ENTRIES: TableSpec = TableSpec {
    name: "sample_entries",
    aliases: &["sample_entries_fts"],
    columns: &["heading", "body"],
    tie_break: &["id"],
    active_column: Some("discarded_at"),
};

#[test]
fn keyword_statement_matches_python() {
    let expected = Statement {
        sql: concat!(
            "SELECT id, pdb.score(id) AS score FROM sample_entries ",
            "WHERE (heading @@@ $1 OR body @@@ $2) AND sample_entries.collection = $3 ",
            "AND sample_entries.id IN ($4, $5) AND discarded_at IS NULL ",
            "ORDER BY score DESC, id ASC LIMIT $6"
        )
        .into(),
        params: vec![
            Bind::Text("\"red fox\" and trail".into()),
            Bind::Text("\"red fox\" and trail".into()),
            Bind::Text("selected".into()),
            Bind::Text("entry-one".into()),
            Bind::Text("entry-two".into()),
            Bind::Limit(7),
        ],
    };
    assert_eq!(
        render(
            &ENTRIES,
            "\"red fox\" AND trail!",
            7,
            &[Filter::Equals("collection", "selected")],
            Some(&["entry-one", "entry-two"]),
        ),
        Some(expected),
    );
    assert!(render(&ENTRIES, "!?", 7, &[], None).is_none());
    assert!(render(&ENTRIES, "fox", 7, &[], Some(&[])).is_none());
    assert_eq!(
        normalize_scores(&[8.0, 2.0, 0.0, -2.0]),
        [1.0, 0.25, 0.0, -0.25]
    );
    assert_eq!(normalize_scores(&[-1.0, 0.0]), [0.0, 0.0]);
}

#[test]
fn keyword_memory_scopes_match_python() {
    let own_project = Filter::Equals("collection", "selected");
    let own_or_global = [
        Filter::Equals("collection", "selected"),
        Filter::IsTrue("global"),
    ];
    let scopes = [
        (
            vec![Filter::IsTrue("global")],
            "sample_entries.global IS TRUE",
            3,
        ),
        (
            vec![own_project, Filter::IsFalse("global")],
            "sample_entries.collection = $3 AND sample_entries.global IS FALSE",
            4,
        ),
        (
            vec![Filter::Any(&own_or_global)],
            "(sample_entries.collection = $3 OR sample_entries.global IS TRUE)",
            4,
        ),
    ];
    for (filters, predicate, limit_bind) in scopes {
        let statement = render(&ENTRIES, "fox", 7, &filters, None);
        let expected_tail = format!(
            "AND {predicate} AND discarded_at IS NULL ORDER BY score DESC, id ASC LIMIT ${limit_bind}"
        );
        assert!(statement.is_some_and(|value| value.sql.ends_with(&expected_tail)));
    }
}

#[test]
fn keyword_tie_break_shapes_match_python() {
    for (columns, order) in [
        (&["id"][..], "id ASC"),
        (&["ordinal", "id"][..], "ordinal ASC, id ASC"),
    ] {
        let table = TableSpec {
            tie_break: columns,
            ..ENTRIES
        };
        let statement = render(&table, "fox", 7, &[], None);
        let order = format!("ORDER BY score DESC, {order} LIMIT $3");
        assert!(statement.is_some_and(|value| value.sql.ends_with(&order)));
    }
}

#[test]
fn keyword_aliases_and_stats_match_python() {
    let specs = [
        ENTRIES,
        TableSpec {
            name: "sample_notes",
            aliases: &["notes_fts"],
            ..ENTRIES
        },
        TableSpec {
            name: "sample_cards",
            aliases: &["cards_fts"],
            ..ENTRIES
        },
        TableSpec {
            name: "sample_symbols",
            aliases: &["symbols_fts"],
            ..ENTRIES
        },
        TableSpec {
            name: "sample_chunks",
            aliases: &["chunks_fts"],
            ..ENTRIES
        },
        TableSpec {
            name: "sample_batches",
            aliases: &[],
            ..ENTRIES
        },
    ];
    for spec in &specs {
        for alias in spec.aliases {
            assert_eq!(
                table_for_alias(&specs, alias).map(|table| table.name),
                Some(spec.name)
            );
        }
    }
    assert!(table_for_alias(&specs, "missing_fts").is_none());
    let mut fitted = FittedIndex::default();
    fitted.fit(&[("entry-one", "fox"), ("entry-two", "trail")]);
    assert_eq!(fitted.len(), 2);
    assert_eq!(fitted.stats(&ENTRIES).document_count, 2);
    assert!(fitted.stats(&ENTRIES).fitted);
    fitted.clear();
    assert!(!fitted.stats(&ENTRIES).fitted);
}

#[test]
fn keyword_fitted_scoring_matches_python() {
    let mut fitted = FittedIndex::default();
    fitted.fit(&[("second", "CAFÉ"), ("first", "café"), ("third", "trail")]);
    assert_eq!(
        fitted.search("café", 2),
        [("first".into(), 1.0), ("second".into(), 1.0)]
    );
    assert!(!fitted.needs_refit());
    fitted.mark_update();
    assert!(fitted.needs_refit());
    fitted.fit(&[("street", "Straße"), ("terminal", "Σίσυφος")]);
    assert_eq!(fitted.search("STRASSE", 10), [("street".into(), 1.0)]);
    assert!(!fitted.needs_refit());
}
