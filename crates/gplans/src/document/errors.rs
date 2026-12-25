use std::borrow::Cow;

use super::PlanSectionKind;

/// What is wrong with one section body. The strings are untrusted plan text.
#[derive(Debug, PartialEq, Eq)]
pub enum PlanSectionDetailErrorKind<'a> {
    MissingAcceptance,
    EmptyAcceptance,
    UnexpectedAcceptance {
        kind: PlanSectionKind,
    },
    MalformedAcceptanceItem {
        item_id: &'a str,
    },
    DuplicateAcceptanceId {
        item_id: &'a str,
    },
    /// An acceptance item, or a deferral's original item, with an id off the dotted grammar.
    InvalidAcceptanceId {
        item_id: Cow<'a, str>,
    },
    ForeignAcceptanceId {
        item_id: &'a str,
    },
    MissingArtifact {
        item_id: &'a str,
    },
    MissingDeferral,
    InvalidDeferralYaml,
    InvalidDeferralMapping,
    InvalidDeferralWrapper,
    MissingDeferralFields {
        fields: Vec<&'static str>,
    },
    /// A list or mapping where a scalar belongs.
    InvalidDeferralField {
        field: &'static str,
    },
    OriginalAcceptanceItemsNotList,
    /// `index` counts from 1.
    OriginalAcceptanceItemNotScalar {
        index: usize,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct PlanSectionDetailError<'a> {
    pub line: usize,
    pub section_id: &'a str,
    pub kind: PlanSectionDetailErrorKind<'a>,
}
