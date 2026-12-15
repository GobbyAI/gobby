//! Expression translation for croniter's field variants. Croner performs the
//! calendar search after this pass has normalized each selector.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;

const RANGES: [(u32, u32); 7] = [
    (0, 59),
    (0, 23),
    (1, 31),
    (1, 12),
    (0, 6),
    (0, 59),
    (1970, 2099),
];
const DOM: usize = 2;
const MONTH: usize = 3;
const DOW: usize = 4;
const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const WEEKDAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
static RANDOM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^R(?:\(([0-9]+)-([0-9]+)\))?(?:/([0-9]+))?$")
        .expect("valid random selector pattern")
});

pub(super) fn normalize(
    field: &str,
    index: usize,
    field_count: usize,
    other_day: &str,
) -> Option<String> {
    let upper = field.to_ascii_uppercase();
    let (min, max) = RANGES[index];
    if upper == "?" {
        return matches!(index, DOM | DOW).then(|| "*".to_owned());
    }
    let mut values = BTreeSet::new();
    let mut qualified = Vec::new();
    let mut qualified_days = BTreeSet::new();
    let mut wildcard = false;
    for raw in upper.split(',') {
        let randomized;
        let item = if raw.starts_with('R') {
            randomized = expand_random(raw, index, min, max)?;
            randomized.as_str()
        } else {
            raw
        };
        if item == "*" {
            wildcard = true;
            continue;
        }
        if index == DOM && item == "L" {
            qualified.push("L".to_owned());
            continue;
        }
        if index == DOW {
            if let Some(day) = item.strip_prefix('L') {
                if !day.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                let day = field_value(day, index, field_count)?;
                qualified_days.insert(day);
                qualified.push(format!("{day}L"));
                continue;
            }
            if let Some((band, nth)) = item.split_once('#') {
                if !nth.bytes().all(|byte| byte.is_ascii_digit()) {
                    return None;
                }
                let nth: u32 = nth.parse().ok()?;
                if !(1..=5).contains(&nth) {
                    return None;
                }
                let days = match band.split_once('-') {
                    // Croniter accepts ranges before '#' only with weekday names.
                    Some((start, end)) if WEEKDAYS.contains(&start) && WEEKDAYS.contains(&end) => {
                        expand_band(band, index, field_count)?
                    }
                    None if WEEKDAYS.contains(&band)
                        || band.bytes().all(|byte| byte.is_ascii_digit()) =>
                    {
                        vec![field_value(band, index, field_count)?]
                    }
                    _ => return None,
                };
                for day in days {
                    qualified_days.insert(day);
                    qualified.push(format!("{day}#{nth}"));
                }
                continue;
            }
        }
        values.extend(expand_band(item, index, field_count)?);
    }
    let field_size = (max - min + 1) as usize;
    if !qualified_days.is_empty() {
        // Croniter allows an unqualified day already present in the qualified
        // set, or a full expansion. Only qualified days determine the matches.
        let expanded = values.union(&qualified_days).count() + usize::from(wildcard);
        if !values.is_subset(&qualified_days) && expanded != field_size {
            return None;
        }
        return Some(qualified.join(","));
    }
    let full = values.len() == field_size;
    if wildcard || (full && (!matches!(index, DOM | DOW) || other_day.contains('*'))) {
        return Some("*".to_owned());
    }
    let normalized = values
        .into_iter()
        .map(|value| value.to_string())
        .chain(qualified)
        .collect::<Vec<_>>();
    (!normalized.is_empty()).then(|| normalized.join(","))
}

fn field_value(raw: &str, index: usize, field_count: usize) -> Option<u32> {
    let numeric = match (raw, index) {
        (_, MONTH) => MONTHS
            .iter()
            .position(|name| *name == raw)
            .map(|i| i as u32 + 1),
        (_, DOW) => WEEKDAYS
            .iter()
            .position(|name| *name == raw)
            .map(|i| i as u32),
        _ => None,
    }
    .or_else(|| raw.parse().ok())?;
    let numeric = match (numeric, index, field_count) {
        (7, DOW, 5) => 0,
        (0, DOM, 6) => 1,
        _ => numeric,
    };
    let (min, max) = RANGES[index];
    (min..=max).contains(&numeric).then_some(numeric)
}

fn expand_band(item: &str, index: usize, field_count: usize) -> Option<Vec<u32>> {
    let (min, max) = RANGES[index];
    let (band, step) = match item.split_once('/') {
        Some((band, step)) => (band, step.parse::<usize>().ok().filter(|step| *step > 0)?),
        None => (item, 1),
    };
    let (low, high) = if band == "*" {
        (min, max)
    } else if let Some((low, high)) = band.split_once('-') {
        let low = field_value(low, index, field_count)?;
        let high = if index == DOM && high == "L" {
            max
        } else {
            field_value(high, index, field_count)?
        };
        (low, high)
    } else {
        let value = field_value(band, index, field_count)?;
        if !item.contains('/') {
            return Some(vec![value]);
        }
        (value, max)
    };
    // An equal-endpoint range covers the whole field, including N/step when N is the maximum.
    let (low, high) = if low == high { (min, max) } else { (low, high) };
    if low <= high {
        return Some((low..=high).step_by(step).collect());
    }

    // Croniter's wrapped range keeps the first segment's step phase and
    // excludes the boundary value when the next step lands exactly on it.
    let mut values: Vec<_> = (low..=max).step_by(step).collect();
    let last = *values.last()?;
    let skipped = (max - last) as usize;
    if step - skipped.min(step) > 1 {
        if let Some(start) = u32::try_from(step - skipped)
            .ok()
            .and_then(|skip| min.checked_add(skip))
        {
            values.extend((start..=high).step_by(step));
        }
    } else {
        values.extend((min..=high).step_by(step));
    }
    Some(values)
}

fn expand_random(item: &str, index: usize, min: u32, max: u32) -> Option<String> {
    let captures = RANDOM.captures(item)?;
    let (low, high) = match (captures.get(1), captures.get(2)) {
        (Some(low), Some(high)) => {
            let low = low.as_str().parse::<u32>().ok()?;
            let high = high.as_str().parse::<u32>().ok()?;
            if low >= high {
                return None;
            }
            (low, high)
        }
        _ => (min, max),
    };
    let random = rand::random::<u32>() >> index;
    match captures.get(3) {
        Some(step) => {
            let step = step.as_str().parse::<u32>().ok().filter(|step| *step > 0)?;
            let first = low.checked_add(random % step)?;
            Some(format!("{first}-{high}/{step}"))
        }
        None => {
            let width = high.checked_sub(low)?.checked_add(1)?;
            Some((low + random % width).to_string())
        }
    }
}
