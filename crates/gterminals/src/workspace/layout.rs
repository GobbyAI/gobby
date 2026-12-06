use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::model::{Error, python_repr};

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Axis {
    Horizontal,
    Vertical,
}

impl TryFrom<&str> for Axis {
    type Error = Error;

    fn try_from(value: &str) -> Result<Self, Error> {
        match value {
            "horizontal" => Ok(Self::Horizontal),
            "vertical" => Ok(Self::Vertical),
            // workspace_layout.py:167–172
            _ => Err(Error::InvalidOp(
                format!(
                    "Split axis must be horizontal or vertical, not {}",
                    python_repr(value)
                )
                .into(),
            )),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Layout {
    Pane {
        pane_id: Uuid,
    },
    Split {
        axis: Axis,
        ratio: f64,
        children: Box<[Layout; 2]>,
    },
}

impl Layout {
    pub(super) fn pane(pane_id: Uuid) -> Self {
        Self::Pane { pane_id }
    }

    fn split(axis: Axis, ratio: f64, left: Self, right: Self) -> Self {
        Self::Split {
            axis,
            ratio,
            children: Box::new([left, right]),
        }
    }

    pub(super) fn validate(&self) -> Result<(), Error> {
        self.validate_node(&mut HashSet::new())
    }

    fn validate_node(&self, panes: &mut HashSet<Uuid>) -> Result<(), Error> {
        match self {
            Self::Pane { pane_id } => {
                if !panes.insert(*pane_id) {
                    // workspace_layout.py:149–152
                    return Err(Error::InvalidOp(
                        "Layout leaf needs a pane uuid that appears once".into(),
                    ));
                }
            }
            Self::Split {
                ratio, children, ..
            } => {
                if !(*ratio > 0.0 && *ratio < 1.0) {
                    // workspace_layout.py:175–178
                    let value = if ratio.is_nan() {
                        "nan".into()
                    } else {
                        format!("{ratio:?}")
                    };
                    let value = match value.split_once('e') {
                        Some((mantissa, exponent)) => {
                            // Rust's Debug omits Python's sign and zero padding for exponents.
                            let (sign, digits) = exponent
                                .strip_prefix('-')
                                .map_or(('+', exponent), |digits| ('-', digits));
                            format!("{mantissa}e{sign}{digits:0>2}")
                        }
                        None => value,
                    };
                    return Err(Error::InvalidOp(
                        format!("Split ratio must be between 0 and 1, not {value}").into(),
                    ));
                }
                for child in children.iter() {
                    child.validate_node(panes)?;
                }
            }
        }
        Ok(())
    }

    fn map_panes(self, transform: &impl Fn(Uuid) -> Self) -> Self {
        match self {
            Self::Pane { pane_id } => transform(pane_id),
            Self::Split {
                axis,
                ratio,
                children,
            } => Self::Split {
                axis,
                ratio,
                children: Box::new(children.map(|child| child.map_panes(transform))),
            },
        }
    }

    pub(super) fn swap(self, first: Uuid, second: Uuid) -> Self {
        self.map_panes(&|pane_id| {
            let pane_id = if pane_id == first {
                second
            } else if pane_id == second {
                first
            } else {
                pane_id
            };
            Self::pane(pane_id)
        })
    }

    pub(super) fn without(self, pane: Uuid) -> Option<Self> {
        match self {
            Self::Pane { pane_id } => (pane_id != pane).then_some(self),
            Self::Split {
                axis,
                ratio,
                children,
            } => {
                let [left, right] = *children;
                match (left.without(pane), right.without(pane)) {
                    (Some(left), Some(right)) => Some(Self::split(axis, ratio, left, right)),
                    (survivor, None) | (None, survivor) => survivor,
                }
            }
        }
    }

    fn contains(&self, pane: Uuid) -> bool {
        match self {
            Self::Pane { pane_id } => *pane_id == pane,
            Self::Split { children, .. } => children.iter().any(|child| child.contains(pane)),
        }
    }

    pub(super) fn place(
        layout: Option<Self>,
        pane: Uuid,
        beside: Option<Uuid>,
        axis: Axis,
    ) -> Result<Self, Error> {
        let Some(layout) = layout else {
            return Ok(Self::pane(pane));
        };
        let Some(beside) = beside else {
            return Ok(Self::split(axis, 0.5, layout, Self::pane(pane)));
        };
        if !layout.contains(beside) {
            // workspace_layout.py:219–220
            return Err(Error::NotFound(
                format!("Pane {beside} is not in the target tab").into(),
            ));
        }
        Ok(layout.map_panes(&|id| {
            if id == beside {
                Self::split(axis, 0.5, Self::pane(id), Self::pane(pane))
            } else {
                Self::pane(id)
            }
        }))
    }
}
