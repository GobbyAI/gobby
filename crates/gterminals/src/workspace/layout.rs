use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::model::Error;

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
            _ => Err(Error::InvalidOp(
                "Split axis must be horizontal or vertical",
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
                    return Err(Error::InvalidOp("A pane may appear only once in a layout"));
                }
            }
            Self::Split {
                ratio, children, ..
            } => {
                if !(*ratio > 0.0 && *ratio < 1.0) {
                    return Err(Error::InvalidOp("Split ratio must be between 0 and 1"));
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
            return Err(Error::NotFound("Pane is not in the target tab"));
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
