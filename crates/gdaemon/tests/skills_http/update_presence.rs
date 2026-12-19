//! Presence on the native skill update. An omitted nullable field keeps its column, a null
//! clears it and a value sets it. Named difference ba1e0c20: Python's route nulls every
//! omitted nullable field.

use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use axum::http::{Method, StatusCode};
use gobby_skills::family::SkillsFamily;
use gobby_skills::model::RegistryEvent;
use gobby_skills::scanner::Scanner;
use gobby_test_support::database::RunDatabase;
use serde_json::{Map, Value, json};
use tokio::runtime::Runtime;

use super::replay::snapshot;
use super::restore_defaults::{isolated, operator, registry, send};

const ID: &str = "b4440000-0000-4000-8000-0000000000c1";
const SEEDED_METADATA: &str = r#"{"category": "synthetic"}"#;
/// Metadata the runtime validator refuses: `gobby.runtime` must be a mapping.
const INVALID_METADATA: &str = r#"{"gobby": {"runtime": "node"}}"#;

/// The five nullable columns as seeded.
fn seeded() -> Value {
    json!({
        "version": "2.0.0",
        "license": "MIT",
        "compatibility": "synthetic",
        "allowed_tools": ["Read"],
        "metadata": {"category": "synthetic"},
    })
}

/// A new value for each nullable column.
fn replacements() -> Value {
    json!({
        "version": "3.1.0",
        "license": "Apache-2.0",
        "compatibility": "synthetic-revised",
        "allowed_tools": ["Read", "Write"],
        "metadata": {"category": "revised"},
    })
}

/// A body naming one field.
fn only(field: &str, value: Value) -> Value {
    let mut body = Map::new();
    body.insert(field.to_owned(), value);
    Value::Object(body)
}

/// An update body `depth` containers deep: the body, `metadata`, then nested lists.
fn nested_body(depth: usize) -> Value {
    let mut value = json!([]);
    for _ in 3..depth {
        value = Value::Array(vec![value]);
    }
    json!({"metadata": {"category": value}})
}

struct Fixture {
    run: RunDatabase,
    db: postgres::Client,
    runtime: Runtime,
    family: SkillsFamily,
    events: Arc<Mutex<Vec<RegistryEvent>>>,
}

impl Fixture {
    /// `None` when no isolated test hub is configured.
    fn start() -> Result<Option<Self>> {
        let Some((run, db)) = isolated()? else {
            return Ok(None);
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (registry, events) = runtime.block_on(async { registry(run.url()) })?;
        let family = SkillsFamily::with_http_services(registry, Arc::new(Scanner::embedded()));
        Ok(Some(Self {
            run,
            db,
            runtime,
            family,
            events,
        }))
    }

    /// Replace the skill with one whose nullable columns are seeded, with `metadata` stored.
    fn seed(&mut self, metadata: &str) -> Result<()> {
        self.db.execute("DELETE FROM skills", &[])?;
        self.db.execute(
            "INSERT INTO skills (id, name, description, content, version, license,
                                 compatibility, allowed_tools, metadata, enabled, source_type)
             VALUES ($1::text::uuid, 'synthetic-presence', 'Synthetic presence skill.',
                     'Body.', '2.0.0', 'MIT', 'synthetic', '[\"Read\"]'::jsonb,
                     $2::text::jsonb, true, 'local')",
            &[&ID, &metadata],
        )?;
        self.events.lock().expect("test events lock").clear();
        Ok(())
    }

    fn put(&self, body: &Value) -> Result<(StatusCode, Value)> {
        self.runtime.block_on(send(
            &self.family,
            Method::PUT,
            &format!("/api/skills/{ID}"),
            operator(),
            Some(body.clone()),
        ))
    }

    fn stored(&mut self) -> Result<Value> {
        let row = self.db.query_one(
            "SELECT to_jsonb(s)::text FROM skills s WHERE id = $1::text::uuid",
            &[&ID],
        )?;
        Ok(serde_json::from_str(row.get::<_, &str>(0))?)
    }

    /// Refused with `detail`: no write and no event.
    fn assert_refused(&mut self, body: &Value, detail: &str) -> Result<()> {
        let before = snapshot(&mut self.db)?;
        let (status, reply) = self.put(body)?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert_eq!(reply, json!({"detail": detail}));
        assert_eq!(snapshot(&mut self.db)?, before);
        assert!(self.events.lock().expect("test events lock").is_empty());
        Ok(())
    }

    fn finish(self) -> Result<()> {
        drop(self.db);
        self.run.teardown()?;
        Ok(())
    }
}

#[test]
fn skills_update_keeps_each_omitted_nullable_column() -> Result<()> {
    let Some(mut fixture) = Fixture::start()? else {
        return Ok(());
    };
    let seeded = seeded();
    let columns = seeded.as_object().context("seeded columns")?;
    let mut bodies = vec![
        json!({}),
        json!({"enabled": false}),
        json!({"description": "Revised."}),
    ];
    for (field, value) in replacements().as_object().context("replacements")? {
        bodies.push(only(field, Value::Null));
        bodies.push(only(field, value.clone()));
    }
    for body in &bodies {
        fixture.seed(SEEDED_METADATA)?;
        let (status, reply) = fixture.put(body)?;
        assert_eq!(status, StatusCode::OK, "{body}: {reply}");
        let stored = fixture.stored()?;
        for (field, seed) in columns {
            if body.get(field).is_none() {
                assert_eq!(&stored[field], seed, "{body}: stored {field}");
                assert_eq!(&reply[field], seed, "{body}: reply {field}");
            }
        }
    }
    fixture.finish()
}

#[test]
fn skills_update_keeps_stored_metadata_it_does_not_supply_unvalidated() -> Result<()> {
    let Some(mut fixture) = Fixture::start()? else {
        return Ok(());
    };
    fixture.seed(INVALID_METADATA)?;
    let (status, reply) = fixture.put(&json!({"enabled": false}))?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let stored = fixture.stored()?;
    assert_eq!(stored["enabled"], json!(false));
    assert_eq!(
        stored["metadata"],
        serde_json::from_str::<Value>(INVALID_METADATA)?
    );
    fixture.finish()
}

#[test]
fn skills_update_null_clears_and_value_sets_each_nullable_column() -> Result<()> {
    let Some(mut fixture) = Fixture::start()? else {
        return Ok(());
    };
    for (field, value) in replacements().as_object().context("replacements")? {
        for wanted in [Value::Null, value.clone()] {
            fixture.seed(SEEDED_METADATA)?;
            let (status, reply) = fixture.put(&only(field, wanted.clone()))?;
            assert_eq!(status, StatusCode::OK, "{field}: {reply}");
            assert_eq!(fixture.stored()?[field], wanted, "stored {field}");
            assert_eq!(reply[field], wanted, "reply {field}");
        }
    }
    fixture.finish()
}

#[test]
fn skills_update_refuses_supplied_invalid_metadata_without_write() -> Result<()> {
    let Some(mut fixture) = Fixture::start()? else {
        return Ok(());
    };
    fixture.seed(SEEDED_METADATA)?;
    let invalid: Value = serde_json::from_str(INVALID_METADATA)?;
    fixture.assert_refused(
        &json!({"metadata": invalid}),
        "metadata.gobby.runtime must be a mapping",
    )?;
    fixture.finish()
}

/// Characterization: the route parses its body with serde_json's default recursion limit,
/// which takes 127 nested containers and refuses the 128th.
#[test]
fn skills_update_body_takes_127_containers_and_refuses_128() -> Result<()> {
    let Some(mut fixture) = Fixture::start()? else {
        return Ok(());
    };
    fixture.seed(SEEDED_METADATA)?;
    let deepest = nested_body(127);
    let (status, reply) = fixture.put(&deepest)?;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(fixture.stored()?["metadata"], deepest["metadata"]);
    fixture.seed(SEEDED_METADATA)?;
    fixture.assert_refused(&nested_body(128), "Invalid JSON request body")?;
    fixture.finish()
}
