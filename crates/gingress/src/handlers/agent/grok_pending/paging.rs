//! Stable storage identities for losslessly staged context pieces.

use crate::adapters::degradation::{ContextError, ContextPiece};

use super::PendingComponent;

fn staged_page(id: &str) -> bool {
    let Some((length, tail)) = id.strip_prefix("page:").and_then(|s| s.split_once(':')) else {
        return false;
    };
    let Ok(length) = length.parse::<usize>() else {
        return false;
    };
    let Some((_, suffix)) = tail.split_at_checked(length) else {
        return false;
    };
    let Some((number, total)) = suffix.strip_prefix(':').and_then(|s| s.split_once(':')) else {
        return false;
    };
    matches!(
        (number.parse::<usize>(), total.parse::<usize>()),
        (Ok(number), Ok(total)) if total > 1 && (1..=total).contains(&number)
    )
}

fn stored_parts(component: &PendingComponent) -> Vec<(&str, &str)> {
    if !component.parts.is_empty()
        && component.parts.iter().all(|(_, body)| !body.is_empty())
        && component
            .parts
            .iter()
            .map(|(_, body)| body.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
            == component.text
    {
        component
            .parts
            .iter()
            .map(|(label, body)| (label.as_str(), body.as_str()))
            .collect()
    } else {
        vec![(&component.id, &component.text)]
    }
}

/// Split an original component once. Persist rendered text and label together,
/// leaving receipt metadata exclusively on its final piece.
pub fn stage_component(
    component: &PendingComponent,
    limit: usize,
    mut split: impl FnMut(&str, &str, usize) -> Result<Vec<ContextPiece>, ContextError>,
) -> Result<Vec<PendingComponent>, ContextError> {
    if staged_page(&component.id) {
        return Ok(vec![component.clone()]);
    }
    let mut pieces = Vec::new();
    for (part, body) in stored_parts(component) {
        let pages = split(part, body, limit)?;
        if pages.is_empty() {
            return Err(ContextError::Unpageable("pending context".to_owned()));
        }
        pieces.extend(pages);
    }
    let total = pieces.len();
    Ok(pieces
        .into_iter()
        .enumerate()
        .map(|(index, piece)| {
            let number = index + 1;
            let id = if total == 1 {
                component.id.clone()
            } else {
                format!(
                    "page:{}:{}:{number}:{total}",
                    component.id.len(),
                    component.id
                )
            };
            let text = piece.text().into_owned();
            let label = piece.label().into_owned();
            PendingComponent {
                id,
                parts: vec![(label, text.clone())],
                text,
                message_ids: if number == total {
                    component.message_ids.clone()
                } else {
                    Vec::new()
                },
                staged_effects: if number == total {
                    component.staged_effects.clone()
                } else {
                    Default::default()
                },
            }
        })
        .collect())
}
