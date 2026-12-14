use crate::{
    history::History,
    model::Snapshot,
    render::clock,
    report::{Cell, Column, Key, Report, Row},
    search::{Metric, Query},
};
use std::{collections::BTreeMap, sync::Arc};

static COLUMNS: &[Column] = &[
    Column::text("Application", 226),
    Column::number("CPU time", 105),
    Column::number("Peak memory", 110),
    Column::number("I/O read", 100),
    Column::number("I/O written", 100),
    Column::number("Received", 100),
    Column::number("Sent", 100),
    Column::number("Instances", 76),
    Column::text("Last seen", 95),
    Column::text("Path", 320),
];

#[derive(Default)]
struct Totals {
    name: Arc<str>,
    path: Option<Arc<str>>,
    app_id: Option<Arc<str>>,
    cpu_ms: f64,
    read: Transfer,
    write: Transfer,
    rx: Transfer,
    tx: Transfer,
    last: u64,
    peak: u64,
    current: u64,
    instances: u32,
}

#[derive(Default)]
struct Transfer {
    millibytes: Option<u128>,
}

impl Transfer {
    fn add(&mut self, rate: Option<u64>, millis: u64) {
        if let Some(rate) = rate
            && millis != 0
        {
            let total = self.millibytes.get_or_insert(0);
            *total = total.saturating_add(u128::from(rate) * u128::from(millis));
        }
    }

    fn cell(&self) -> Cell {
        self.millibytes.map_or(Cell::Missing, |total| {
            Cell::Bytes(u64::try_from(total / 1000).unwrap_or(u64::MAX))
        })
    }
}

#[derive(Default)]
pub struct Ledger {
    totals: BTreeMap<Arc<str>, Totals>,
    previous: Option<u64>,
    since: Option<u64>,
}
impl Ledger {
    pub fn push(&mut self, s: &Snapshot) {
        self.since.get_or_insert(s.clock_ms);
        let delta = s
            .at_ms
            .saturating_sub(self.previous.replace(s.at_ms).unwrap_or(s.at_ms));
        let core_ms = s.cores.len() as f64 * delta as f64 / 100.;
        for t in self.totals.values_mut() {
            t.current = 0;
            t.instances = 0;
        }
        for p in &s.processes {
            let activity = s.telemetry.activity.get(&p.id.pid);
            let path = activity.and_then(|a| a.path.as_ref());
            let key = path.unwrap_or(&p.name);
            let t = self.totals.entry(key.clone()).or_insert_with(|| Totals {
                name: p.name.clone(),
                path: path.cloned(),
                ..Default::default()
            });
            if t.app_id.is_none() {
                t.app_id = activity.and_then(|a| a.app_id.clone());
            }
            t.instances += 1;
            t.last = s.clock_ms;
            t.current = t.current.saturating_add(p.memory);
            t.peak = t.peak.max(t.current);
            if let Some(cpu) = p.cpu {
                t.cpu_ms += f64::from(cpu) * core_ms;
            }
            t.read.add(p.read_bps, delta);
            t.write.add(p.write_bps, delta);
            if let Some(activity) = activity {
                t.rx.add(activity.rx_bps, delta);
                t.tx.add(activity.tx_bps, delta);
            }
        }
    }
    pub fn through(history: &History) -> Self {
        let mut ledger = Self::default();
        for frame in history.frames().iter().take(history.index() + 1) {
            ledger.push(frame);
        }
        ledger
    }
    pub fn app_id(&self, key: &str) -> Option<&str> {
        self.totals.get(key)?.app_id.as_deref()
    }
    pub fn since(&self) -> String {
        self.since.map_or_else(
            || "Waiting for samples".into(),
            |n| format!("Totals since {}", clock(n)),
        )
    }
    pub fn report(&self, q: &Query) -> Report {
        let mut report = Report {
            columns: COLUMNS,
            rows: Vec::with_capacity(self.totals.len()),
        };
        for (key, t) in &self.totals {
            let status = if t.instances == 0 {
                "exited"
            } else {
                "running"
            };
            if !q.is_empty()
                && !q.matches_metrics(
                    &[
                        ("name", &t.name),
                        ("path", t.path.as_deref().unwrap_or("")),
                        ("status", status),
                    ],
                    &[
                        ("instances", Metric::Count(Some(t.instances.into()))),
                        ("memory", Metric::Count(Some(t.peak))),
                    ],
                )
            {
                continue;
            }
            report.rows.push(Row::new(
                Key::App(key.to_string()),
                vec![
                    Cell::Text(t.name.clone()),
                    Cell::Millis(t.cpu_ms.round() as u64),
                    Cell::Bytes(t.peak),
                    t.read.cell(),
                    t.write.cell(),
                    t.rx.cell(),
                    t.tx.cell(),
                    Cell::Count(t.instances as u64),
                    clock(t.last).into(),
                    t.path.clone().map_or(Cell::Missing, Cell::Text),
                ],
            ));
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Process, ProcessId};
    #[test]
    fn app_totals_use_elapsed_time_and_simultaneous_peaks_even_after_exit() {
        let mut book = Ledger::default();
        let mut frame = Snapshot {
            at_ms: 1234,
            clock_ms: 0,
            cpu: Some(50.),
            cores: vec![50., 50.],
            memory_total: 110,
            memory_used: 100,
            processes: vec![],
            telemetry: Default::default(),
        };
        for pid in 1..3 {
            frame.processes.push(Process {
                id: ProcessId { pid, created: 0 },
                name: Arc::from("app"),
                cpu: Some(25.),
                memory: 30,
                read_bps: Some(64),
                write_bps: Some(1),
                threads: 1,
                handles: 2,
                parent_pid: 0,
            });
        }
        book.push(&frame);
        frame.at_ms += 1500;
        book.push(&frame);
        frame.processes.clear();
        frame.at_ms += 500;
        book.push(&frame);
        let t = &book.totals["app"];
        assert_eq!(t.instances, 0);
        assert_eq!(t.peak, 60);
        assert_eq!(t.cpu_ms, 1500.);
        let report = book.report(&Query::parse("status:exited instances:0 memory:60"));
        let cells = &report.rows[0].cells;
        assert!(matches!(cells[3], Cell::Bytes(192)));
        assert!(matches!(cells[4], Cell::Bytes(3)));
        assert!(matches!(cells[6], Cell::Missing));
        assert!(book.report(&Query::parse("status:running")).rows.is_empty());
    }
}
