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

/// The narrowest and shortest pane an interactive agent needs (workspace_layout.py:37–38).
const MIN_PANE_COLUMNS: i64 = 80;
const MIN_PANE_ROWS: i64 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arrangement {
    Balanced,
    Tiled,
}

impl TryFrom<&str> for Arrangement {
    type Error = Error;

    fn try_from(value: &str) -> Result<Self, Error> {
        match value {
            "balanced" => Ok(Self::Balanced),
            "tiled" => Ok(Self::Tiled),
            // workspace_layout.py:41–47
            _ => Err(Error::InvalidOp(
                format!(
                    "Unknown tab arrangement {}; use balanced or tiled",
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

    pub(super) fn set_pane_ratio(&mut self, pane: Uuid, new_ratio: f64) {
        if let Self::Split {
            ratio, children, ..
        } = self
        {
            if children
                .iter()
                .any(|child| matches!(child, Self::Pane { pane_id } if *pane_id == pane))
            {
                *ratio = new_ratio;
            } else {
                for child in children.iter_mut() {
                    child.set_pane_ratio(pane, new_ratio);
                }
            }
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

    fn collect_panes(self, panes: &mut Vec<Self>) {
        match self {
            pane @ Self::Pane { .. } => panes.push(pane),
            Self::Split { children, .. } => {
                let [left, right] = *children;
                left.collect_panes(panes);
                right.collect_panes(panes);
            }
        }
    }

    /// Arranges the tab's panes in reading order (workspace_layout.py:50–91).
    pub(super) fn balanced(
        self,
        columns: i64,
        rows: Option<i64>,
        arrangement: Arrangement,
    ) -> Result<Self, Error> {
        if columns < MIN_PANE_COLUMNS {
            return Err(Error::InvalidOp(
                format!("A tab needs at least {MIN_PANE_COLUMNS} columns").into(),
            ));
        }
        let Some(rows) = rows.filter(|rows| *rows >= MIN_PANE_ROWS) else {
            return Err(Error::InvalidOp(
                format!("Supply the tab viewport rows (at least {MIN_PANE_ROWS})").into(),
            ));
        };
        let mut panes = Vec::new();
        self.collect_panes(&mut panes);
        let total = panes.len();
        // A count is bounded by the panes in one tab, so it fits every integer type.
        let wide = |count: usize| i64::try_from(count).unwrap_or(i64::MAX);
        let fit = columns.saturating_add(1) / (MIN_PANE_COLUMNS + 1);
        let count = total.min(usize::try_from(fit).unwrap_or(usize::MAX));
        let (per_column, remainder) = (total / count, total % count);
        let deepest = wide(per_column + usize::from(remainder > 0));
        let fits_columns = rows >= deepest.saturating_mul(MIN_PANE_ROWS + 1) - 1;
        if arrangement == Arrangement::Balanced && fits_columns {
            let mut panes = panes.into_iter();
            let stacks = (0..count)
                .map(|index| {
                    let size = per_column + usize::from(index < remainder);
                    let stack: Vec<Self> = panes.by_ref().take(size).collect();
                    join(stack, &even(rows, size), Axis::Vertical)
                })
                .collect();
            return Ok(join(stacks, &even(columns, count), Axis::Horizontal));
        }
        let per_row = total.div_ceil((total - 1).isqrt() + 1);
        let depth = total.div_ceil(per_row);
        if wide(depth) * 2 - 1 > rows || wide(per_row) * 2 - 1 > columns {
            return Err(Error::InvalidOp(
                format!(
                    "{total} panes cannot fit {columns}x{rows}, even tiled {depth} rows deep. \
                     Enlarge the tab before retrying."
                )
                .into(),
            ));
        }
        let mut panes = panes.into_iter();
        let tiers = (0..depth)
            .map(|_| {
                let tier: Vec<Self> = panes.by_ref().take(per_row).collect();
                let width = tier.len();
                join(tier, &even(columns, width), Axis::Horizontal)
            })
            .collect();
        Ok(join(tiers, &even(rows, depth), Axis::Vertical))
    }
}

/// Splits `total` cells into `count` extents within one cell of each other
/// (workspace_layout.py:94–97).
fn even(total: i64, count: usize) -> Vec<i64> {
    let divisor = i64::try_from(count).unwrap_or(i64::MAX);
    let spare = total - divisor + 1;
    let (size, extra) = (spare.div_euclid(divisor), spare.rem_euclid(divisor));
    (0..divisor)
        .map(|index| size + i64::from(index < extra))
        .collect()
}

/// Lays `nodes` along `axis` at `sizes` cells, one divider cell between each
/// (workspace_layout.py:100–111).
fn join(mut nodes: Vec<Layout>, sizes: &[i64], axis: Axis) -> Layout {
    if nodes.len() == 1
        && let Some(node) = nodes.pop()
    {
        return node;
    }
    let middle = nodes.len() / 2;
    let span = |sizes: &[i64]| -> i64 {
        sizes.iter().sum::<i64>() + i64::try_from(sizes.len()).unwrap_or(i64::MAX) - 1
    };
    let (first, second) = (span(&sizes[..middle]), span(&sizes[middle..]));
    let right = nodes.split_off(middle);
    // Python divides the same two cell counts as floats.
    let ratio = first as f64 / (first + second) as f64;
    Layout::split(
        axis,
        ratio,
        join(nodes, &sizes[..middle], axis),
        join(right, &sizes[middle..], axis),
    )
}
