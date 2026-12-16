//! Query-string parsing with FastAPI's validation answers, and the SQL filters the admin
//! reads share.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Response, StatusCode};
use serde_json::{Value, json};
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::{Reach, reply};

/// The query's parameters. A repeated name keeps its last value, as FastAPI reads a scalar.
pub(crate) type Pairs = HashMap<String, String>;

pub(crate) fn pairs(query: Option<&str>) -> Pairs {
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

/// FastAPI's 422 items, collected in parameter order.
#[derive(Default)]
pub(crate) struct Checks(Vec<Value>);

impl Checks {
    fn fail(&mut self, kind: &str, name: &str, message: String, input: &str, ctx: Value) {
        self.0.push(json!({
            "type": kind,
            "loc": ["query", name],
            "msg": message,
            "input": input,
            "ctx": ctx,
        }));
    }

    /// An integer parameter bounded by `ge` and `le`; `default` when it is absent.
    pub(crate) fn int(
        &mut self,
        pairs: &Pairs,
        name: &str,
        default: Option<i64>,
        ge: i64,
        le: i64,
    ) -> Option<i64> {
        let Some(raw) = pairs.get(name) else {
            return default;
        };
        let Ok(value) = raw.parse::<i64>() else {
            self.0.push(json!({
                "type": "int_parsing",
                "loc": ["query", name],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
                "input": raw,
            }));
            return default;
        };
        if value < ge {
            let message = format!("Input should be greater than or equal to {ge}");
            self.fail("greater_than_equal", name, message, raw, json!({"ge": ge}));
        } else if value > le {
            let message = format!("Input should be less than or equal to {le}");
            self.fail("less_than_equal", name, message, raw, json!({"le": le}));
        }
        Some(value)
    }

    /// A string parameter that must be one of `allowed`, which `pattern` spells.
    pub(crate) fn pattern(
        &mut self,
        pairs: &Pairs,
        name: &str,
        default: &'static str,
        allowed: &[&'static str],
        pattern: &str,
    ) -> &'static str {
        let Some(raw) = pairs.get(name) else {
            return default;
        };
        if let Some(value) = allowed.iter().copied().find(|value| *value == raw) {
            return value;
        }
        let message = format!("String should match pattern '{pattern}'");
        self.fail(
            "string_pattern_mismatch",
            name,
            message,
            raw,
            json!({"pattern": pattern}),
        );
        default
    }

    /// The 422 answer when any parameter failed.
    pub(crate) fn refusal(self) -> Option<Response<Body>> {
        (!self.0.is_empty())
            .then(|| reply((StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": self.0}))))
    }
}

/// The `project_id` selector as Python reads it: an empty value selects nothing.
pub(crate) fn selector(pairs: &Pairs) -> Option<&str> {
    pairs
        .get("project_id")
        .map(String::as_str)
        .filter(|value| !value.is_empty())
}

type Param = Box<dyn ToSql + Sync + Send>;

/// `WHERE 1=1` followed by the filter's clauses, and their parameters.
#[derive(Default)]
pub(crate) struct Filter {
    sql: String,
    params: Vec<Param>,
}

impl Filter {
    /// Appends ` AND <clause>`, where `{}` in `clause` stands for the new parameter.
    pub(crate) fn and<T: ToSql + Sync + Send + 'static>(&mut self, clause: &str, value: T) {
        let placeholder = self.bind(value);
        self.sql.push_str(" AND ");
        self.sql.push_str(&clause.replace("{}", &placeholder));
    }

    /// Adds a parameter and returns its placeholder, for SQL the caller writes itself.
    pub(crate) fn bind<T: ToSql + Sync + Send + 'static>(&mut self, value: T) -> String {
        self.params.push(Box::new(value));
        format!("${}", self.params.len())
    }

    /// `column` no older than `amount` of `unit` (`hour` or `day`) before now.
    pub(crate) fn newer_than(&mut self, column: &str, amount: i64, unit: &str) {
        let clause =
            format!("{column} >= NOW() - ({{}}::bigint::double precision * INTERVAL '1 {unit}')");
        self.and(&clause, amount);
    }

    /// Restricts a confined caller to its project's rows and the rows of no project.
    pub(crate) fn reach(&mut self, reach: Reach) {
        if let Reach::Confined(project) = reach {
            self.and("(project_id = {} OR project_id IS NULL)", project);
        }
    }

    /// The project selector, or `Err` when it is not a project id, which Python's query
    /// fails on.
    pub(crate) fn project(&mut self, selector: Option<&str>) -> Result<(), uuid::Error> {
        if let Some(selector) = selector {
            self.and("project_id = {}", Uuid::parse_str(selector)?);
        }
        Ok(())
    }

    pub(crate) fn sql(&self) -> &str {
        &self.sql
    }

    pub(crate) fn params(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.params
            .iter()
            .map(|param| param.as_ref() as &(dyn ToSql + Sync))
            .collect()
    }
}
