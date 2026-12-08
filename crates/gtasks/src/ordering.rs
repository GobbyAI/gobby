use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};

use chrono::{DateTime, Utc};
use uuid::Uuid;

pub(crate) struct Key {
    pub id: Uuid,
    pub parent: Option<Uuid>,
    pub priority: i32,
    pub created_at: DateTime<Utc>,
    pub blockers: Vec<Uuid>,
}

pub(crate) fn hierarchy(keys: &[Key]) -> Vec<Uuid> {
    let by_id = keys
        .iter()
        .enumerate()
        .map(|(index, key)| (key.id, index))
        .collect::<HashMap<_, _>>();
    let mut groups: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    for (index, key) in keys.iter().enumerate() {
        let parent = key.parent.and_then(|parent| by_id.get(&parent).copied());
        groups.entry(parent).or_default().push(index);
    }
    for siblings in groups.values_mut() {
        *siblings = sort_siblings(siblings, keys, &by_id);
    }
    let mut pending = groups.remove(&None).unwrap_or_default();
    pending.reverse();
    let mut ordered = Vec::with_capacity(keys.len());
    while let Some(index) = pending.pop() {
        ordered.push(keys[index].id);
        if let Some(children) = groups.remove(&Some(index)) {
            pending.extend(children.into_iter().rev());
        }
    }
    ordered
}

fn sort_siblings(siblings: &[usize], keys: &[Key], by_id: &HashMap<Uuid, usize>) -> Vec<usize> {
    let local = siblings
        .iter()
        .enumerate()
        .map(|(local, index)| (*index, local))
        .collect::<HashMap<_, _>>();
    let mut successors = vec![Vec::new(); siblings.len()];
    let mut degree = vec![0; siblings.len()];
    for (dependent, &index) in siblings.iter().enumerate() {
        for blocker in &keys[index].blockers {
            if let Some(&blocker) = by_id.get(blocker).and_then(|index| local.get(index)) {
                successors[blocker].push(dependent);
                degree[dependent] += 1;
            }
        }
    }
    let mut sequence = 0;
    let mut queue = BinaryHeap::new();
    let mut enqueue = |queue: &mut BinaryHeap<_>, local: usize| {
        let key = &keys[siblings[local]];
        queue.push(Reverse((key.priority, key.created_at, sequence, local)));
        sequence += 1;
    };
    for (index, &parents) in degree.iter().enumerate() {
        if parents == 0 {
            enqueue(&mut queue, index);
        }
    }
    let mut ordered = Vec::with_capacity(siblings.len());
    while let Some(Reverse((_, _, _, next))) = queue.pop() {
        ordered.push(siblings[next]);
        for &dependent in &successors[next] {
            degree[dependent] -= 1;
            if degree[dependent] == 0 {
                enqueue(&mut queue, dependent);
            }
        }
    }
    let mut cyclic = siblings
        .iter()
        .copied()
        .zip(degree)
        .filter_map(|(index, degree)| (degree > 0).then_some(index))
        .collect::<Vec<_>>();
    cyclic.sort_by_key(|&index| (keys[index].priority, keys[index].created_at));
    ordered.extend(cyclic);
    ordered
}
