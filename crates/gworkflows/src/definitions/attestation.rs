//! Closure-rule attestation contracts.
//!
//! Ports `AttestationReferenceShape`, `AttestationShape` and `AttestationAuthorship` from
//! src/gobby/workflows/definitions.py:480-539.
//!
//! Recorded differences (coordinator ruling, RULE-1A/evidence/commit2-question-applies-when.md):
//! - `applies_when` is checked for type and nonempty only. Python also refuses text that fails
//!   `SafeExpressionEvaluator.validate_syntax`; that parser is RULE-1H's, which adds the check
//!   here. No native write path may admit bodies before it does.
//! - `value_pattern` compiles with `regex`, else with the exact-pinned `fancy-regex` fallback,
//!   and is refused only when both refuse. A pattern Python's `re` accepts and both refuse is a
//!   fail-closed difference.
//! - The converse is recorded too (coordinator ruling, 11:10 AM Central): a pattern either Rust
//!   engine accepts and Python's `re` refuses, such as `\p{L}`, `(?<n>a)` or `a**`, is admitted.
//!   The Rust engines' syntax is the product's syntax, and no Python-syntax emulator is built.
//!   Native rule writes activate only once no Python reader of rule rows remains, or after they
//!   add a refusal for patterns Python cannot compile (D19). Pinned by
//!   `value_pattern_tests::admits_rust_syntax_python_refuses`.

use serde_json::{Map, Value};

use super::body::fields;
use super::body::{BodyValidationError, ErrorKind, Result};

/// The evidence reference a closure rule can accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestationReferenceShape {
    pub scheme: String,
    pub value_pattern: String,
}

impl AttestationReferenceShape {
    fn parse(value: &Value, path: &str) -> Result<Self> {
        let obj = fields::object(value, path)?;
        fields::deny_unknown(obj, &["scheme", "value_pattern"], path)?;
        let scheme = fields::req_nonempty_str(obj, "scheme", path)?;
        let value_pattern = fields::req_nonempty_str(obj, "value_pattern", path)?;
        if !pattern_compiles(&value_pattern) {
            return Err(BodyValidationError::new(
                fields::join(path, "value_pattern"),
                ErrorKind::Invalid("value_pattern is not a valid regex"),
            ));
        }
        Ok(Self {
            scheme,
            value_pattern,
        })
    }

    fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("scheme".into(), Value::from(self.scheme.as_str()));
        out.insert(
            "value_pattern".into(),
            Value::from(self.value_pattern.as_str()),
        );
        Value::Object(out)
    }
}

fn pattern_compiles(pattern: &str) -> bool {
    regex::Regex::new(pattern).is_ok() || fancy_regex::Regex::new(pattern).is_ok()
}

/// What a closure rule can accept for these kinds, enforced when evidence is recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestationShape {
    pub kinds: Vec<String>,
    pub result: Option<String>,
    pub reference: Option<AttestationReferenceShape>,
    /// Expression over `task` alone; the shape applies to every task when absent.
    pub applies_when: Option<String>,
}

impl AttestationShape {
    pub(super) fn parse(value: &Value, path: &str) -> Result<Self> {
        let obj = fields::object(value, path)?;
        fields::deny_unknown(obj, &["kinds", "result", "reference", "applies_when"], path)?;
        let kinds = fields::req_nonempty_str_list(obj, "kinds", path)?;
        let result = fields::opt_nonempty_str(obj, "result", path)?;
        let reference = fields::present(obj, "reference")
            .map(|value| AttestationReferenceShape::parse(value, &fields::join(path, "reference")))
            .transpose()?;
        let applies_when = fields::opt_nonempty_str(obj, "applies_when", path)?;
        if result.is_none() && reference.is_none() {
            return Err(BodyValidationError::new(
                path,
                ErrorKind::Invalid("attestation_shape must declare a result or reference"),
            ));
        }
        Ok(Self {
            kinds,
            result,
            reference,
            applies_when,
        })
    }

    pub(super) fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("kinds".into(), Value::from(self.kinds.clone()));
        out.insert("result".into(), fields::opt_string_value(&self.result));
        out.insert(
            "reference".into(),
            self.reference
                .as_ref()
                .map_or(Value::Null, AttestationReferenceShape::to_value),
        );
        out.insert(
            "applies_when".into(),
            fields::opt_string_value(&self.applies_when),
        );
        Value::Object(out)
    }
}

/// Which kinds make an author the task's implementer, and which kinds are its makers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttestationAuthorship {
    /// Recording this kind makes its author the task's implementer.
    pub implementation_kind: String,
    /// Kinds the implementer may record; every other kind is review.
    pub maker_kinds: Vec<String>,
}

impl AttestationAuthorship {
    pub(super) fn parse(value: &Value, path: &str) -> Result<Self> {
        let obj = fields::object(value, path)?;
        fields::deny_unknown(obj, &["implementation_kind", "maker_kinds"], path)?;
        let implementation_kind = fields::req_nonempty_str(obj, "implementation_kind", path)?;
        let maker_kinds = fields::req_nonempty_str_list(obj, "maker_kinds", path)?;
        if !maker_kinds.contains(&implementation_kind) {
            return Err(BodyValidationError::new(
                path,
                ErrorKind::Invalid(
                    "attestation_authorship maker_kinds must include implementation_kind",
                ),
            ));
        }
        Ok(Self {
            implementation_kind,
            maker_kinds,
        })
    }

    pub(super) fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert(
            "implementation_kind".into(),
            Value::from(self.implementation_kind.as_str()),
        );
        out.insert("maker_kinds".into(), Value::from(self.maker_kinds.clone()));
        Value::Object(out)
    }
}

#[cfg(test)]
mod value_pattern_tests {
    use serde_json::json;

    use crate::definitions::RuleDefinitionBody;

    fn body(pattern: &str) -> serde_json::Value {
        json!({
            "event": "task_close",
            "effects": [{"type": "block", "reason": "r"}],
            "attestation_shape": {
                "kinds": ["synthetic"],
                "reference": {"scheme": "s", "value_pattern": pattern},
            },
        })
    }

    /// Python 3.14.3 `re.compile` refuses each of these, so Python refuses the body; the Rust
    /// engine union admits it by ruling. A pattern both engines refuse is still refused.
    #[test]
    fn admits_rust_syntax_python_refuses() {
        for pattern in [r"\p{L}", "(?<n>a)", "a**"] {
            let parsed = RuleDefinitionBody::parse(&body(pattern));
            assert!(parsed.is_ok(), "{pattern} must be admitted: {parsed:?}");
        }
        assert!(RuleDefinitionBody::parse(&body("(")).is_err());
    }
}
