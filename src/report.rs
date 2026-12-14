use crate::model::ProcessId;
use crate::telemetry::GpuBytes;
use std::{cmp::Ordering, fmt, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    Process(ProcessId),
    Group(String),
    App(String),
    Startup(String),
    Service(String),
}

pub struct Column {
    pub name: &'static str,
    pub width: i32,
    pub right: bool,
}
impl Column {
    pub const fn text(name: &'static str, width: i32) -> Self {
        Self {
            name,
            width,
            right: false,
        }
    }
    pub const fn number(name: &'static str, width: i32) -> Self {
        Self {
            name,
            width,
            right: true,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Cell {
    Text(Arc<str>),
    Count(u64),
    Bytes(u64),
    Gpu(GpuBytes),
    Rate(u64),
    Percent(f32),
    Millis(u64),
    Missing,
}
impl From<&str> for Cell {
    fn from(s: &str) -> Self {
        Self::Text(Arc::from(s))
    }
}
impl From<String> for Cell {
    fn from(s: String) -> Self {
        Self::Text(Arc::from(s))
    }
}

pub struct Size(pub u64);
impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 < 1024 {
            return write!(f, "{} B", self.0);
        }
        let mut n = self.0 as f64 / 1024.;
        for unit in ["KiB", "MiB", "GiB", "TiB"] {
            if n < 1024. {
                return write!(f, "{n:.1} {unit}");
            }
            n /= 1024.;
        }
        write!(f, "{n:.1} PiB")
    }
}
impl fmt::Display for Cell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(s) => f.write_str(s),
            Self::Count(n) => n.fmt(f),
            Self::Bytes(n) => Size(*n).fmt(f),
            Self::Gpu(reading) => match reading {
                GpuBytes::Measured(n) => Size(*n).fmt(f),
                GpuBytes::Recovered(n) => write!(f, "{}*", Size(*n)),
                GpuBytes::Invalid => f.write_str("Invalid"),
                GpuBytes::Unavailable => f.write_str("—"),
            },
            Self::Rate(n) => write!(f, "{}/s", Size(*n)),
            Self::Percent(n) => write!(f, "{n:.1}%"),
            Self::Millis(n) => write!(
                f,
                "{}:{:02}:{:02}.{:01}",
                n / 3600000,
                (n / 60000) % 60,
                (n / 1000) % 60,
                (n / 100) % 10
            ),
            Self::Missing => f.write_str("—"),
        }
    }
}
impl Cell {
    fn compare(&self, other: &Self, ascending: bool) -> Ordering {
        let order = match (self, other) {
            (Self::Missing, Self::Missing) => Ordering::Equal,
            (Self::Missing, _) => return Ordering::Greater,
            (_, Self::Missing) => return Ordering::Less,
            (Self::Text(a), Self::Text(b)) => a
                .bytes()
                .map(|b| b.to_ascii_lowercase())
                .cmp(b.bytes().map(|b| b.to_ascii_lowercase())),
            (Self::Count(a), Self::Count(b))
            | (Self::Bytes(a), Self::Bytes(b))
            | (Self::Rate(a), Self::Rate(b))
            | (Self::Millis(a), Self::Millis(b)) => a.cmp(b),
            (Self::Percent(a), Self::Percent(b)) => a.total_cmp(b),
            (Self::Gpu(a), Self::Gpu(b)) => match (a.value(), b.value()) {
                (Some(a), Some(b)) => a.cmp(&b),
                (a, b) => return b.is_some().cmp(&a.is_some()),
            },
            _ => Ordering::Equal,
        };
        if ascending { order } else { order.reverse() }
    }
}

pub struct Row {
    pub key: Key,
    pub cells: Vec<Cell>,
    pub icon: i32,
    pub children: Vec<Row>,
    pub expanded: bool,
    pub depth: usize,
    pub branch: bool,
    pub exited: bool,
    pub highlight: Option<crate::highlight::Mark>,
}
impl Row {
    pub fn gpu_note(&self) -> Option<&'static str> {
        if self
            .cells
            .iter()
            .any(|cell| matches!(cell, Cell::Gpu(GpuBytes::Invalid)))
        {
            Some("GPU memory counters disagree with the adapter. No reliable value available.")
        } else if self
            .cells
            .iter()
            .any(|cell| matches!(cell, Cell::Gpu(GpuBytes::Recovered(_))))
        {
            Some(
                "* Using GPU segment usage because the Windows process counter exceeded adapter usage or capacity.",
            )
        } else if matches!(self.key, Key::Group(_))
            && self
                .cells
                .iter()
                .any(|cell| matches!(cell, Cell::Gpu(GpuBytes::Measured(_))))
        {
            Some(
                "GPU memory shows the largest member per pool. Processes can share the same allocations.",
            )
        } else {
            None
        }
    }

    pub fn new(key: Key, cells: Vec<Cell>) -> Self {
        Self {
            key,
            cells,
            icon: -1,
            children: Vec::new(),
            expanded: false,
            depth: 0,
            branch: false,
            exited: false,
            highlight: None,
        }
    }
}

#[derive(Default)]
pub struct Report {
    pub columns: &'static [Column],
    pub rows: Vec<Row>,
}

#[derive(Clone, Copy, Debug)]
pub struct Order {
    pub column: usize,
    pub ascending: bool,
}
impl Order {
    pub fn compare(self, a: &Row, b: &Row) -> Ordering {
        let mut order = a.cells[self.column].compare(&b.cells[self.column], self.ascending);
        if self.column != 0 && order == Ordering::Equal {
            order = a.cells[0].compare(&b.cells[0], true);
        }
        order.then_with(|| a.key.cmp(&b.key))
    }
    pub fn sort(self, rows: &mut [Row]) {
        rows.sort_unstable_by(|a, b| self.compare(a, b));
    }
}
impl Report {
    pub fn arrange(&mut self, order: Order) {
        if order.column >= self.columns.len() {
            return;
        }
        order.sort(&mut self.rows);
        let children: usize = self
            .rows
            .iter()
            .filter(|r| r.expanded)
            .map(|r| r.children.len())
            .sum();
        if children == 0 {
            return;
        }
        let mut flat = Vec::with_capacity(self.rows.len() + children);
        for mut row in self.rows.drain(..) {
            let mut children = std::mem::take(&mut row.children);
            let expanded = row.expanded;
            flat.push(row);
            if expanded {
                order.sort(&mut children);
                for child in &mut children {
                    child.depth = 1;
                }
                flat.append(&mut children);
            }
        }
        self.rows = flat;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identical_names_and_values_sort_by_path_or_process_generation() {
        let mut rows = [
            Key::Group("D:\\editor.exe".into()),
            Key::Process(ProcessId { pid: 4, created: 8 }),
            Key::Group("C:\\editor.exe".into()),
            Key::Process(ProcessId { pid: 4, created: 2 }),
        ]
        .map(|key| Row::new(key, vec!["editor.exe".into(), Cell::Count(3)]));
        Order {
            column: 1,
            ascending: false,
        }
        .sort(&mut rows);
        assert!(matches!(
            rows[0].key,
            Key::Process(ProcessId { created: 2, .. })
        ));
        assert_eq!(rows[2].key, Key::Group("C:\\editor.exe".into()));
    }

    #[test]
    fn missing_rates_stay_last_and_children_stay_with_sorted_parents() {
        let row = |id: u32, usage: Cell| {
            Row::new(
                Key::Process(ProcessId {
                    pid: id,
                    created: 1,
                }),
                vec!["Editor".into(), usage],
            )
        };
        let mut group = row(1, Cell::Percent(55.));
        group.expanded = true;
        group.children = vec![row(8, Cell::Percent(40.)), row(9, Cell::Percent(15.))];
        const COLUMNS: &[Column] = &[Column::text("Name", 130), Column::number("CPU", 80)];
        let mut r = Report {
            columns: COLUMNS,
            rows: vec![row(0, Cell::Missing), group, row(7, Cell::Percent(90.))],
        };
        r.arrange(Order {
            column: 1,
            ascending: false,
        });
        assert_eq!(
            r.rows
                .iter()
                .map(|r| match r.key {
                    Key::Process(p) => p.pid,
                    _ => unreachable!(),
                })
                .collect::<Vec<_>>(),
            [7, 1, 8, 9, 0]
        );
    }
}
