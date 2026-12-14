use crate::{
    history::History,
    model::{Process, ProcessId, Snapshot},
    report::{Order, Row},
};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) struct Entry<'a> {
    pub process: &'a Process,
    pub frame: &'a Snapshot,
    pub started: bool,
    pub exited: bool,
}

pub(super) fn recent(h: &History, duration: u64, age: u64) -> (Vec<Entry<'_>>, Option<u64>) {
    let frames = h.frames();
    let Some(current) = h.current() else {
        return (Vec::new(), None);
    };
    let end = h.index();
    let now = current
        .at_ms
        .saturating_add(if h.reviewing() { 0 } else { age });
    let mut start = end;
    while start > 0 && now - frames[start].at_ms < duration {
        start -= 1;
    }
    if start == end {
        return (
            current
                .processes
                .iter()
                .map(|p| Entry {
                    process: p,
                    frame: current,
                    started: false,
                    exited: false,
                })
                .collect(),
            None,
        );
    }
    // Include a baseline sample outside the interval. Initial occupants are never new.
    let mut spans = HashMap::with_capacity(current.processes.len());
    for (i, frame) in frames.iter().enumerate().take(end + 1).skip(start) {
        for p in &frame.processes {
            let span = spans.entry(p.id).or_insert((i, i, p));
            span.1 = i;
            span.2 = p;
        }
    }
    let mut next = None;
    let mut entries = Vec::with_capacity(spans.len());
    for (first, last, process) in spans.into_values() {
        let exited = last != end;
        let started = first != start && !exited;
        if started || exited {
            let change = if exited { last + 1 } else { first };
            let remaining = duration.saturating_sub(now - frames[change].at_ms);
            if remaining == 0 && exited {
                continue;
            }
            if !h.reviewing() && remaining > 0 {
                next = Some(next.map_or(remaining, |prior: u64| prior.min(remaining)));
            }
        }
        entries.push(Entry {
            process,
            frame: &frames[last],
            started,
            exited,
        });
    }
    (entries, next)
}

pub(super) struct Node {
    pub id: ProcessId,
    pub parent: u32,
    pub matched: bool,
    pub row: Row,
}

pub(super) fn flatten(
    mut nodes: Vec<Node>,
    order: Order,
    closed: &HashSet<ProcessId>,
    filtering: bool,
) -> Vec<Row> {
    if order.column < super::COLUMNS.len() {
        nodes.sort_unstable_by(|a, b| order.compare(&a.row, &b.row));
    }
    let by_id: BTreeMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(i, node)| (node.id, i))
        .collect();
    let parents: Vec<_> = nodes
        .iter()
        .map(|node| {
            if node.parent == 0 || node.parent == node.id.pid {
                return None;
            }
            // The newest strictly older generation cannot form a cycle.
            let bound = ProcessId {
                pid: node.parent,
                created: node.id.created,
            };
            let (id, &index) = by_id.range(..bound).next_back()?;
            (id.pid == node.parent).then_some(index)
        })
        .collect();
    let mut visible = vec![false; nodes.len()];
    for (i, node) in nodes.iter().enumerate() {
        if !node.matched {
            continue;
        }
        let mut current = Some(i);
        while let Some(index) = current {
            if visible[index] {
                break;
            }
            visible[index] = true;
            current = parents[index];
        }
    }
    let mut children = vec![Vec::new(); nodes.len()];
    let mut pending = Vec::new();
    for (i, parent) in parents.into_iter().enumerate().rev() {
        if !visible[i] {
            continue;
        }
        if let Some(p) = parent {
            children[p].push(i);
        } else {
            pending.push((i, 0));
        }
    }
    let mut out = Vec::with_capacity(nodes.len());
    let mut nodes: Vec<_> = nodes.into_iter().map(Some).collect();
    while let Some((i, depth)) = pending.pop() {
        let Node { mut row, id, .. } = nodes[i].take().unwrap();
        row.depth = depth;
        row.branch = !children[i].is_empty();
        row.expanded = row.branch && (filtering || !closed.contains(&id));
        if row.expanded {
            pending.extend(children[i].iter().map(|&child| (child, depth + 1)));
        }
        out.push(row);
    }
    out
}
