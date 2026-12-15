//! Record-time authorship and correction refusals, judged against a task's locked history.
//!
//! Which closure rules apply is decided before this module: each selected rule reaches it
//! as an `AuthorshipDeclaration`, in selection order. No kind is named here.

use serde_json::Value;

/// One selected closure rule's split between the implementation kind and the maker kinds.
pub(super) struct AuthorshipDeclaration<'a> {
    pub(super) rule: &'a str,
    pub(super) implementation_kind: &'a str,
    pub(super) maker_kinds: &'a [String],
}

/// Refuse a review kind from the task's implementer, or implementation from a reviewer.
///
/// Every record counts, superseded records included. A candidate is a reference value, so the
/// same candidate under another scheme matches. A review that names a different candidate
/// does not count against an implementation; one that names none counts against every
/// implementation, and an implementation that names none is judged against every review.
/// The first declaration that refuses names the rule.
pub(super) fn authorship_refusal(
    kind: &str,
    session_id: &str,
    history: &[Value],
    candidate: Option<&str>,
    waived: bool,
    declarations: &[AuthorshipDeclaration<'_>],
) -> Option<String> {
    if waived {
        return None;
    }
    let maker = |record: &Value, declaration: &AuthorshipDeclaration<'_>| {
        declaration
            .maker_kinds
            .iter()
            .any(|made| record["kind"] == made.as_str())
    };
    for declaration in declarations {
        let implementation = declaration.implementation_kind;
        if kind == implementation {
            let reviewed = history.iter().any(|record| {
                record["session_id"] == session_id
                    && !maker(record, declaration)
                    && (candidate.is_none()
                        || record_candidate(record).is_none_or(|named| Some(named) == candidate))
            });
            if reviewed {
                return Some(format!(
                    "{} rule: this session already recorded review on this task, so it cannot \
                     record '{kind}'. Route the implementation to a seat that did not review it.",
                    declaration.rule
                ));
            }
            continue;
        }
        if declaration.maker_kinds.iter().any(|made| made == kind) {
            continue;
        }
        let implemented = history
            .iter()
            .any(|record| record["session_id"] == session_id && record["kind"] == implementation);
        if implemented {
            return Some(format!(
                "{} rule: this session recorded '{implementation}' on this task, so it cannot \
                 record review '{kind}'. Route the review to an independent seat.",
                declaration.rule
            ));
        }
    }
    None
}

/// A record's candidate is its reference value, whatever the scheme.
fn record_candidate(record: &Value) -> Option<&str> {
    record["reference"]["value"].as_str()
}

/// Refuse a correction that names no earlier record of the same kind, another author's
/// record, or a record that was already corrected.
pub(super) fn supersession_refusal(
    supersedes_id: Option<&str>,
    kind: &str,
    session_id: &str,
    history: &[Value],
) -> Option<&'static str> {
    let target = supersedes_id?;
    let Some(previous) = history
        .iter()
        .find(|record| record["id"] == target && record["kind"] == kind)
    else {
        return Some("correction must name the same task and attestation kind");
    };
    if previous["session_id"] != session_id {
        return Some("only the original author may correct an attestation");
    }
    if history
        .iter()
        .any(|record| record["supersedes_id"] == target)
    {
        return Some("attestation was already superseded");
    }
    None
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{AuthorshipDeclaration, authorship_refusal, supersession_refusal};

    const MAKE: &str = "fixture-make";
    const PLAN: &str = "fixture-plan";
    const CHECK: &str = "fixture-check";
    const SESSION: &str = "fixture-session-a";
    const OTHER: &str = "fixture-session-b";

    fn makers() -> Vec<String> {
        vec![MAKE.to_owned(), PLAN.to_owned()]
    }

    fn declaration<'a>(rule: &'a str, makers: &'a [String]) -> AuthorshipDeclaration<'a> {
        AuthorshipDeclaration {
            rule,
            implementation_kind: MAKE,
            maker_kinds: makers,
        }
    }

    fn record(
        id: &str,
        kind: &str,
        session_id: &str,
        reference: Option<(&str, &str)>,
        supersedes_id: Option<&str>,
    ) -> Value {
        json!({
            "id": id,
            "kind": kind,
            "session_id": session_id,
            "reference": reference.map(|(scheme, value)| json!({"scheme": scheme, "value": value})),
            "supersedes_id": supersedes_id,
        })
    }

    fn implementation_refusal(rule: &str) -> String {
        format!(
            "{rule} rule: this session already recorded review on this task, so it cannot \
             record '{MAKE}'. Route the implementation to a seat that did not review it."
        )
    }

    #[test]
    fn refuses_implementation_after_the_same_session_reviewed_the_candidate() {
        let makers = makers();
        let rules = [declaration("fixture-closure-rule", &makers)];
        let named = [record(
            "r1",
            CHECK,
            SESSION,
            Some(("fixture-scheme", "cand-a")),
            None,
        )];
        let unnamed = [record("r1", CHECK, SESSION, None, None)];
        assert_eq!(
            authorship_refusal(MAKE, SESSION, &named, Some("cand-a"), false, &rules),
            Some(implementation_refusal("fixture-closure-rule")),
            "the same candidate under another scheme was reviewed by this session"
        );
        assert_eq!(
            authorship_refusal(MAKE, SESSION, &unnamed, Some("cand-b"), false, &rules),
            Some(implementation_refusal("fixture-closure-rule")),
            "a review that names no candidate counts against every implementation"
        );
    }

    #[test]
    fn refuses_an_implementation_without_a_candidate_after_any_same_session_review() {
        let makers = makers();
        let rules = [declaration("fixture-closure-rule", &makers)];
        let history = [record("r1", CHECK, SESSION, Some(("git", "cand-a")), None)];
        assert_eq!(
            authorship_refusal(MAKE, SESSION, &history, None, false, &rules),
            Some(implementation_refusal("fixture-closure-rule"))
        );
    }

    #[test]
    fn allows_implementation_of_another_candidate_or_after_another_sessions_review() {
        let makers = makers();
        let rules = [declaration("fixture-closure-rule", &makers)];
        let own = [record("r1", CHECK, SESSION, Some(("git", "cand-a")), None)];
        let other = [record("r1", CHECK, OTHER, None, None)];
        assert_eq!(
            authorship_refusal(MAKE, SESSION, &own, Some("cand-b"), false, &rules),
            None,
            "a review of a different candidate does not count"
        );
        assert_eq!(
            authorship_refusal(MAKE, SESSION, &other, None, false, &rules),
            None,
            "another session's review does not count"
        );
    }

    #[test]
    fn refuses_a_review_from_the_implementer() {
        let makers = makers();
        let rules = [declaration("fixture-closure-rule", &makers)];
        let history = [record("r1", MAKE, SESSION, Some(("git", "cand-a")), None)];
        assert_eq!(
            authorship_refusal(CHECK, SESSION, &history, Some("cand-b"), false, &rules),
            Some(format!(
                "fixture-closure-rule rule: this session recorded '{MAKE}' on this task, so it \
                 cannot record review '{CHECK}'. Route the review to an independent seat."
            ))
        );
    }

    #[test]
    fn exempts_maker_kinds_and_waived_authors() {
        let makers = makers();
        let rules = [declaration("fixture-closure-rule", &makers)];
        let history = [record("r1", MAKE, SESSION, None, None)];
        assert_eq!(
            authorship_refusal(PLAN, SESSION, &history, None, false, &rules),
            None,
            "a maker kind is not review"
        );
        assert_eq!(
            authorship_refusal(CHECK, SESSION, &history, None, true, &rules),
            None,
            "a waived author is not judged"
        );
    }

    #[test]
    fn names_the_first_refusing_declaration() {
        let makers = makers();
        let exempting = vec![MAKE.to_owned(), CHECK.to_owned()];
        let rules = [
            AuthorshipDeclaration {
                rule: "fixture-exempting-rule",
                implementation_kind: MAKE,
                maker_kinds: &exempting,
            },
            declaration("fixture-closure-rule", &makers),
            declaration("fixture-second-rule", &makers),
        ];
        let history = [record("r1", MAKE, SESSION, None, None)];
        assert_eq!(
            authorship_refusal(CHECK, SESSION, &history, None, false, &rules),
            Some(format!(
                "fixture-closure-rule rule: this session recorded '{MAKE}' on this task, so it \
                 cannot record review '{CHECK}'. Route the review to an independent seat."
            )),
            "a declaration that makes the kind a maker kind is skipped"
        );
    }

    #[test]
    fn refuses_invalid_corrections() {
        let history = [
            record("r1", CHECK, SESSION, None, None),
            record("r2", CHECK, SESSION, None, Some("r1")),
            record("r3", MAKE, SESSION, None, None),
        ];
        let same_kind = "correction must name the same task and attestation kind";
        assert_eq!(
            supersession_refusal(Some("missing"), CHECK, SESSION, &history),
            Some(same_kind)
        );
        assert_eq!(
            supersession_refusal(Some("r3"), CHECK, SESSION, &history),
            Some(same_kind)
        );
        assert_eq!(
            supersession_refusal(Some("r2"), CHECK, OTHER, &history),
            Some("only the original author may correct an attestation")
        );
        assert_eq!(
            supersession_refusal(Some("r1"), CHECK, SESSION, &history),
            Some("attestation was already superseded")
        );
        assert_eq!(
            supersession_refusal(Some("r2"), CHECK, SESSION, &history),
            None
        );
        assert_eq!(supersession_refusal(None, CHECK, SESSION, &history), None);
    }
}
