mod tree;

use crate::{
    highlight::{Kind, Mark, Palette},
    history::History,
    model::{Process, ProcessId},
    report::{Cell, Column, Key, Order, Report, Row},
    search::{Metric, Query},
    telemetry::{Activity, GpuBytes},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Mode {
    Grouped,
    Tree,
    Flat,
}

pub fn read_mode<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Mode, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Current(Mode),
        Old(bool),
    }
    Ok(match <Stored as serde::Deserialize>::deserialize(de)? {
        Stored::Current(mode) => mode,
        Stored::Old(true) => Mode::Grouped,
        Stored::Old(false) => Mode::Flat,
    })
}

pub struct Browser {
    pub groups: HashSet<String>,
    pub collapsed: HashSet<ProcessId>,
    pub palette: Palette,
    pub sampled: std::time::Instant,
    pub expires: Option<u64>,
}

impl Browser {
    pub fn new(palette: Palette) -> Self {
        Self {
            groups: HashSet::new(),
            collapsed: HashSet::new(),
            palette,
            sampled: std::time::Instant::now(),
            expires: None,
        }
    }
}

pub(crate) static COLUMNS: &[Column] = &[
    Column::text("Name", 210),
    Column::number("PID", 66),
    Column::number("CPU", 70),
    Column::number("Memory", 101),
    Column::number("I/O read", 99),
    Column::number("I/O write", 99),
    Column::number("Network", 100),
    Column::number("GPU", 77),
    Column::number("GPU dedicated", 118),
    Column::number("GPU shared", 111),
    Column::number("Threads", 71),
    Column::number("Handles", 74),
    Column::number("Parent PID", 89),
    Column::text("User", 160),
    Column::text("Publisher", 210),
    Column::text("Path", 400),
    Column::number("Received", 103),
    Column::number("Sent", 103),
    Column::text("Status", 145),
];

#[derive(Default)]
struct Usage {
    cpu: Option<f32>,
    memory: u64,
    read: Option<u64>,
    write: Option<u64>,
    threads: u64,
    handles: u64,
    gpu: Option<f32>,
    dedicated: GpuBytes,
    shared: GpuBytes,
    rx: Option<u64>,
    tx: Option<u64>,
}
fn sum(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(n) = value {
        *total = Some(total.unwrap_or_default().saturating_add(n))
    }
}
fn percent(total: &mut Option<f32>, value: Option<f32>) {
    if let Some(n) = value {
        *total = Some((total.unwrap_or_default() + n).min(100.))
    }
}
// Group members can map the same surface. Adding their counters double-counts it.
fn largest(a: GpuBytes, b: GpuBytes) -> GpuBytes {
    if a == GpuBytes::Invalid || b == GpuBytes::Invalid {
        return GpuBytes::Invalid;
    }
    if b.value() > a.value() { b } else { a }
}

fn network(rx: Option<u64>, tx: Option<u64>) -> Option<u64> {
    Some(rx?.saturating_add(tx?))
}
impl Usage {
    fn add(&mut self, p: &Process, a: &Activity) {
        percent(&mut self.cpu, p.cpu);
        self.memory = self.memory.saturating_add(p.memory);
        sum(&mut self.read, p.read_bps);
        sum(&mut self.write, p.write_bps);
        self.threads += u64::from(p.threads);
        self.handles += u64::from(p.handles);
        percent(&mut self.gpu, a.gpu);
        self.dedicated = largest(self.dedicated, a.gpu_dedicated);
        self.shared = largest(self.shared, a.gpu_shared);
        sum(&mut self.rx, a.rx_bps);
        sum(&mut self.tx, a.tx_bps);
    }
    fn row(self, key: Key, name: Arc<str>, p: Option<&Process>, a: &Activity, icon: i32) -> Row {
        let num = |n: Option<u32>| n.map_or(Cell::Missing, |v| Cell::Count(v as u64));
        let rate = |n: Option<u64>| n.map_or(Cell::Missing, Cell::Rate);
        let text = |s: &Option<Arc<str>>| s.clone().map_or(Cell::Missing, Cell::Text);
        let mut row = Row::new(
            key,
            vec![
                Cell::Text(name),
                num(p.map(|p| p.id.pid)),
                self.cpu.map_or(Cell::Missing, Cell::Percent),
                Cell::Bytes(self.memory),
                rate(self.read),
                rate(self.write),
                rate(network(self.rx, self.tx)),
                self.gpu.map_or(Cell::Missing, Cell::Percent),
                Cell::Gpu(self.dedicated),
                Cell::Gpu(self.shared),
                Cell::Count(self.threads),
                Cell::Count(self.handles),
                num(p.map(|p| p.parent_pid)),
                if p.is_some() {
                    text(&a.user)
                } else {
                    Cell::Missing
                },
                text(&a.publisher),
                text(&a.path),
                rate(self.rx),
                rate(self.tx),
                Cell::Missing,
            ],
        );
        row.icon = icon;
        row
    }
}

struct Member<'a> {
    process: &'a Process,
    activity: &'a Activity,
    flags: u32,
    state: Arc<str>,
}

impl Member<'_> {
    fn matches(&self, q: &Query) -> bool {
        use Metric::{Count, Percent};
        let p = self.process;
        let a = self.activity;
        q.is_empty()
            || q.matches_metrics(
                &[
                    ("name", &p.name),
                    ("user", a.user.as_deref().unwrap_or("")),
                    ("path", a.path.as_deref().unwrap_or("")),
                    ("publisher", a.publisher.as_deref().unwrap_or("")),
                    ("command", a.command.as_deref().unwrap_or("")),
                    ("status", &self.state),
                ],
                &[
                    ("pid", Count(Some(p.id.pid.into()))),
                    ("parent", Count(Some(p.parent_pid.into()))),
                    ("memory", Count(Some(p.memory))),
                    ("cpu", Percent(p.cpu)),
                    ("threads", Count(Some(p.threads.into()))),
                    ("handles", Count(Some(p.handles.into()))),
                    ("gpu", Percent(a.gpu)),
                    ("vram", Count(a.gpu_dedicated.value())),
                    ("shared", Count(a.gpu_shared.value())),
                    ("read", Count(p.read_bps)),
                    ("write", Count(p.write_bps)),
                    ("network", Count(network(a.rx_bps, a.tx_bps))),
                ],
            )
    }

    fn mark(&self, palette: &Palette) -> Option<Mark> {
        palette.mark(self.flags, |query| self.matches(query))
    }

    fn row(self, icon: i32, mark: Option<Mark>, exited: bool) -> Row {
        let p = self.process;
        let mut usage = Usage::default();
        usage.add(p, self.activity);
        let mut row = usage.row(
            Key::Process(p.id),
            p.name.clone(),
            Some(p),
            self.activity,
            icon,
        );
        row.highlight = mark;
        row.exited = exited;
        if exited {
            for i in [2, 4, 5, 6, 7, 16, 17] {
                row.cells[i] = Cell::Missing;
            }
        }
        row.cells[18] = Cell::Text(self.state);
        row
    }
}

fn status(flags: u32) -> Arc<str> {
    let mut label = String::from(if flags & Kind::Exited.bit() != 0 {
        "Exited"
    } else if flags & Kind::Started.bit() != 0 {
        "Running, new"
    } else {
        "Running"
    });
    for kind in [
        Kind::Suspended,
        Kind::Partial,
        Kind::Debugged,
        Kind::Elevated,
        Kind::Efficiency,
        Kind::UiAccess,
        Kind::Managed,
        Kind::Packaged,
        Kind::Service,
        Kind::System,
        Kind::Own,
        Kind::Subsystem,
        Kind::Job,
        Kind::Background,
        Kind::Protected,
        Kind::Wow64,
    ] {
        if flags & kind.bit() != 0 {
            label.push_str(", ");
            label.push_str(kind.label());
        }
    }
    label.into()
}

impl Browser {
    pub fn build(
        &mut self,
        history: &History,
        q: &Query,
        mode: Mode,
        order: Order,
        mut icon: impl FnMut(&Activity) -> i32,
    ) -> Report {
        use tree::{Node, recent};
        let mut report = Report {
            columns: COLUMNS,
            rows: Vec::new(),
        };
        let (entries, expiry) = recent(
            history,
            self.palette.duration,
            self.sampled.elapsed().as_millis() as u64,
        );
        self.expires = expiry;
        let absent = Activity::default();
        let mut groups: HashMap<&str, Vec<Member<'_>>> = HashMap::new();
        let mut states = HashMap::new();
        let mut nodes = Vec::new();
        let mut active = HashSet::new();
        for e in entries {
            let p = e.process;
            let a = e.frame.telemetry.activity.get(&p.id.pid).unwrap_or(&absent);
            let flags = a.classes
                | if e.exited {
                    Kind::Exited.bit()
                } else if e.started {
                    Kind::Started.bit()
                } else {
                    0
                };
            let member = Member {
                process: p,
                activity: a,
                flags,
                state: states.entry(flags).or_insert_with(|| status(flags)).clone(),
            };
            if mode == Mode::Grouped && !e.exited {
                groups
                    .entry(a.path.as_deref().unwrap_or(&p.name))
                    .or_default()
                    .push(member);
                continue;
            }
            let matched = member.matches(q);
            if !matched && mode != Mode::Tree {
                continue;
            }
            let mark = member.mark(&self.palette);
            let row = member.row(icon(a), mark, e.exited);
            if mode == Mode::Tree {
                if !self.collapsed.is_empty() && !history.reviewing() {
                    active.insert(p.id);
                }
                nodes.push(Node {
                    id: p.id,
                    parent: p.parent_pid,
                    matched,
                    row,
                });
            } else {
                report.rows.push(row);
            }
        }
        if mode == Mode::Tree {
            if !history.reviewing() {
                self.collapsed.retain(|id| active.contains(id));
            }
            report.rows = tree::flatten(nodes, order, &self.collapsed, !q.is_empty());
            return report;
        }
        for (key, mut members) in groups {
            let count = members.len();
            if count == 1 {
                let member = members.pop().unwrap();
                if member.matches(q) {
                    let mark = member.mark(&self.palette);
                    let image = icon(member.activity);
                    report.rows.push(member.row(image, mark, false));
                }
                continue;
            }
            let first = members.iter().min_by_key(|m| m.process.id).unwrap();
            let (p, a) = (first.process, first.activity);
            let image = icon(a);
            let open = self.groups.contains(key) || !q.is_empty();
            let mut usage = Usage::default();
            let mut children = Vec::new();
            let mut best: Option<Mark> = None;
            let mut matched_count = 0;
            for member in members {
                usage.add(member.process, member.activity);
                if !member.matches(q) {
                    continue;
                }
                matched_count += 1;
                let mark = member.mark(&self.palette);
                if let Some(candidate) = &mark
                    && best.as_ref().is_none_or(|m| candidate.rank < m.rank)
                {
                    best = Some(candidate.clone());
                }
                if open {
                    children.push(member.row(image, mark, false));
                }
            }
            if matched_count == 0 {
                continue;
            }
            let name = if matched_count == count {
                format!("{} ({count})", p.name)
            } else {
                format!("{} ({matched_count} of {count})", p.name)
            };
            let mut row = usage.row(Key::Group(key.to_owned()), name.into(), None, a, image);
            row.expanded = open;
            row.branch = true;
            row.children = children;
            row.highlight = best;
            report.rows.push(row);
        }
        report.arrange(order);
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlight::Highlighting;
    use crate::model::Snapshot;
    const ORDER: Order = Order {
        column: 1,
        ascending: true,
    };
    fn frame(at_ms: u64, ids: &[(u32, u64, u32)]) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            at_ms,
            clock_ms: at_ms,
            cpu: None,
            cores: vec![],
            memory_used: 1,
            memory_total: 2,
            processes: ids
                .iter()
                .map(|&(pid, created, parent_pid)| Process {
                    id: ProcessId { pid, created },
                    parent_pid,
                    name: format!("p{pid}.exe").into(),
                    threads: 2,
                    handles: 4,
                    memory: 2 << 20,
                    cpu: Some(51.),
                    read_bps: Some(8),
                    write_bps: None,
                })
                .collect(),
            telemetry: Default::default(),
        })
    }

    fn view(browser: &mut Browser, h: &History, q: &str) -> Vec<(u32, usize)> {
        browser
            .build(h, &Query::parse(q), Mode::Tree, ORDER, |_| 0)
            .rows
            .iter()
            .map(|r| {
                let Key::Process(id) = r.key else {
                    panic!("Non-process in tree")
                };
                (id.pid, r.depth)
            })
            .collect()
    }

    #[test]
    fn group_uses_per_pool_peaks_and_filters_match_one_member_not_the_sum() {
        use GpuBytes::*;
        let mut sample = frame(0, &[(4, 1, 0), (8, 2, 0)]);
        let s = Arc::get_mut(&mut sample).unwrap();
        for (pid, dedicated, shared) in [
            (4, Recovered(684 << 20), Measured(23 << 20)),
            (8, Measured(500 << 20), Measured(200 << 20)),
        ] {
            let a = s.telemetry.activity.entry(pid).or_default();
            a.path = Some("Editor.exe".into());
            a.gpu_dedicated = dedicated;
            a.gpu_shared = shared;
        }
        let mut h = History::default();
        h.push(sample);
        let mut browser = Browser::new(Palette::compile(&Highlighting::default()));
        let r = browser.build(&h, &Query::default(), Mode::Grouped, ORDER, |_| 1);
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.rows[0].cells[8].to_string(), "684.0 MiB*");
        assert_eq!(r.rows[0].cells[9].to_string(), "200.0 MiB");
        assert_eq!(
            view(&mut browser, &h, "vram:>600MiB shared:<30MiB"),
            [(4, 0)]
        );
        assert!(view(&mut browser, &h, "vram:>600MiB shared:>100MiB").is_empty());
        assert!(view(&mut browser, &h, "vram:>1GiB").is_empty());
    }

    #[test]
    fn invalid_gpu_measurements_sort_last_and_never_match_zero() {
        use GpuBytes::*;
        let mut sample = frame(0, &[(8, 1, 0), (9, 1, 0), (10, 1, 0)]);
        let s = Arc::get_mut(&mut sample).unwrap();
        for (pid, bytes) in [(8, Invalid), (9, Measured(0)), (10, Recovered(65536))] {
            s.telemetry.activity.entry(pid).or_default().gpu_dedicated = bytes;
        }
        let mut h = History::default();
        h.push(sample);
        let mut b = Browser::new(Palette::compile(&Highlighting::default()));
        assert_eq!(view(&mut b, &h, "vram:0"), [(9, 0)]);
        for ascending in [true, false] {
            let report = b.build(
                &h,
                &Query::default(),
                Mode::Flat,
                Order {
                    column: 8,
                    ascending,
                },
                |_| 1,
            );
            assert_eq!(report.rows[2].cells[8].to_string(), "Invalid");
            assert!(report.rows[2].gpu_note().is_some());
            assert_eq!(
                report.rows[0].cells[1].to_string(),
                if ascending { "9" } else { "10" }
            );
        }
    }

    #[test]
    fn tree_sorts_siblings_and_keeps_search_ancestors_without_reparenting_orphans() {
        let mut h = History::default();
        h.push(frame(
            0,
            &[
                (44, 10, 8),
                (33, 6, 44),
                (2, 4, 12),
                (12, 2, 0),
                (8, 8, 12),
                (7, 9, 12),
                (9, 15, 9),
            ],
        ));
        let mut b = Browser::new(Palette::compile(&Highlighting::default()));
        assert_eq!(
            view(&mut b, &h, ""),
            [(9, 0), (12, 0), (2, 1), (7, 1), (8, 1), (44, 2), (33, 0)]
        );
        b.collapsed.insert(ProcessId {
            pid: 12,
            created: 2,
        });
        assert_eq!(view(&mut b, &h, ""), [(9, 0), (12, 0), (33, 0)]);
        assert_eq!(view(&mut b, &h, "pid:44"), [(12, 0), (8, 1), (44, 2)]);
        assert_eq!(view(&mut b, &h, ""), [(9, 0), (12, 0), (33, 0)]);
    }

    #[test]
    fn zero_and_missing_parent_ids_are_roots_even_with_older_neighbors() {
        let mut h = History::default();
        h.push(frame(0, &[(0, 1, 0), (4, 2, 0), (8, 3, 5), (12, 3, 8)]));
        let mut browser = Browser::new(Palette::compile(&Highlighting::default()));
        assert_eq!(
            view(&mut browser, &h, ""),
            [(0, 0), (4, 0), (8, 0), (12, 0)]
        );
    }

    #[test]
    fn previous_generation_is_read_only_and_replay_uses_cursor_time() {
        let mut h = History::default();
        h.push(frame(0, &[(12, 2, 0), (8, 8, 12)]));
        h.push(frame(1000, &[(12, 10, 0), (8, 8, 12)]));
        h.push(frame(2600, &[(12, 10, 0), (8, 8, 12)]));
        let mut b = Browser::new(Palette::compile(&Highlighting::default()));
        h.seek(0);
        assert_eq!(view(&mut b, &h, "status:new"), []);
        h.seek(1);
        let rows = b
            .build(&h, &Query::default(), Mode::Tree, ORDER, |_| 0)
            .rows;
        assert_eq!(rows.len(), 3);
        assert!(rows[0].exited);
        assert_eq!(
            &*rows[0].highlight.as_ref().unwrap().reason,
            "Exited process"
        );
        assert_eq!(rows[1].depth, 1);
        assert_eq!(&*rows[2].highlight.as_ref().unwrap().reason, "New process");
        h.seek(2);
        assert_eq!(view(&mut b, &h, ""), [(8, 0), (12, 0)]);
        h.seek(1);
        assert_eq!(view(&mut b, &h, "status:exited"), [(12, 0)]);
        b.palette.duration = 0;
        assert_eq!(view(&mut b, &h, "status:exited"), []);
    }

    #[test]
    fn custom_highlight_priority_and_disabled_rules_affect_matching_not_filtering() {
        use crate::highlight::Rule;
        let mut h = History::default();
        h.push(frame(0, &[(8, 1, 0), (9, 2, 0)]));
        let mut options = Highlighting::default();
        for (query, color) in [("cpu:>50%", 1), ("pid:9 memory:>=2MiB", 2)] {
            options.rules.insert(
                0,
                Rule {
                    kind: Kind::Custom,
                    color,
                    query: query.into(),
                    enabled: true,
                },
            );
        }
        let colors = |cfg: &Highlighting| {
            Browser::new(Palette::compile(cfg))
                .build(&h, &Query::default(), Mode::Flat, ORDER, |_| 0)
                .rows
                .into_iter()
                .map(|r| r.highlight.map(|m| m.color))
                .collect::<Vec<_>>()
        };
        assert_eq!(colors(&options), [Some(1), Some(2)]);
        options.rules.swap(0, 1);
        assert_eq!(colors(&options), [Some(1), Some(1)]);
        options.rules[0].enabled = false;
        assert_eq!(colors(&options), [None, Some(2)]);
    }
    #[test]
    fn group_highlight_uses_only_matching_members_and_children_keep_their_own_rules() {
        use crate::highlight::Rule;
        let mut sample = frame(0, &[(4, 1, 0), (8, 2, 0)]);
        let s = Arc::get_mut(&mut sample).unwrap();
        for pid in [4, 8] {
            let activity = s.telemetry.activity.entry(pid).or_default();
            activity.path = Some("editor.exe".into());
            activity.command = Some(format!("editor.exe --tab={pid}").into());
        }
        let mut history = History::default();
        history.push(sample);
        let mut settings = Highlighting::default();
        for (query, color) in [("cpu:>50%", 1), ("cmd:--tab=8 -gpu:0", 2)] {
            settings.rules.insert(
                0,
                Rule {
                    kind: Kind::Custom,
                    enabled: true,
                    color,
                    query: query.into(),
                },
            );
        }
        let mut browser = Browser::new(Palette::compile(&settings));
        let mut colors = |filter| {
            browser
                .build(&history, &Query::parse(filter), Mode::Grouped, ORDER, |_| 0)
                .rows
                .into_iter()
                .map(|row| row.highlight.unwrap().color)
                .collect::<Vec<_>>()
        };
        assert_eq!(colors("memory:2MiB"), [2, 1, 2]);
        assert_eq!(colors("pid:4"), [1, 1]);
    }

    #[test]
    fn matching_a_child_preserves_group_totals_and_excludes_other_paths() {
        let mut s = Snapshot {
            at_ms: 0,
            clock_ms: 0,
            cpu: None,
            cores: vec![],
            memory_used: 4,
            memory_total: 10,
            processes: vec![],
            telemetry: Default::default(),
        };
        for pid in 1..=3 {
            s.processes.push(Process {
                id: ProcessId { pid, created: 1 },
                name: Arc::from("same.exe"),
                parent_pid: 0,
                threads: 1,
                handles: 1,
                memory: 10,
                cpu: Some(4.),
                read_bps: None,
                write_bps: None,
            });
            s.telemetry.activity.entry(pid).or_default().path = Some(Arc::from(if pid == 3 {
                "D:\\same.exe"
            } else {
                "C:\\same.exe"
            }));
        }
        let child = s.processes[1].id;
        let mut h = History::default();
        h.push(Arc::new(s));
        let mut browser = Browser::new(Palette::compile(&Highlighting::default()));
        let r = browser.build(&h, &Query::parse("pid:2"), Mode::Grouped, ORDER, |_| 1);
        assert_eq!(r.rows.len(), 2);
        assert!(matches!(r.rows[0].cells[3], Cell::Bytes(20)));
        assert_eq!(r.rows[1].depth, 1);
        assert_eq!(r.rows[1].key, Key::Process(child));
    }
}
