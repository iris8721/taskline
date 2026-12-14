mod panel;
#[cfg(test)]
mod tests;

use crate::{
    draw::{Color, Face::*, Rect, Surface, rect},
    history::History,
    model::Snapshot,
    render::{CPU, INK, LINE, RAM, SUB, chart, grid, marker},
    report::{Cell, Size},
    telemetry::{Adapter, Disk, Gpu},
    view::View,
};
use panel::Panel;
use windows_sys::Win32::Graphics::Gdi::{DT_CENTER, DT_LEFT, DT_RIGHT};

const DISK: Color = 0x418327;
const NET: Color = 0xb15d15;
const GPU: Color = 0x8b469c;
const SECONDARY: Color = 0x2560a5;
const SELECTED: Color = 0xcce8ff;

#[derive(Clone, Copy, Default, Eq, PartialEq, Debug)]
enum Key {
    #[default]
    Cpu,
    Memory,
    Disk(u32),
    Net(u64),
    Gpu(u64),
    GpuStatus,
}

#[derive(Clone, Copy)]
enum Device<'a> {
    Cpu,
    Memory,
    Disk(&'a Disk),
    Net(&'a Adapter),
    Gpu(usize, &'a Gpu),
    GpuStatus(&'a str),
}

impl Device<'_> {
    fn key(self) -> Key {
        match self {
            Self::Cpu => Key::Cpu,
            Self::Memory => Key::Memory,
            Self::Disk(d) => Key::Disk(d.id),
            Self::Net(a) => Key::Net(a.id),
            Self::Gpu(_, g) => Key::Gpu(g.id),
            Self::GpuStatus(_) => Key::GpuStatus,
        }
    }
}

fn devices(s: &Snapshot) -> impl Iterator<Item = Device<'_>> {
    let t = &s.telemetry;
    [Device::Cpu, Device::Memory]
        .into_iter()
        .chain(t.gpus.iter().enumerate().map(|(i, g)| Device::Gpu(i, g)))
        .chain(t.disks.iter().map(Device::Disk))
        .chain(t.adapters.iter().filter(|a| a.up).map(Device::Net))
        .chain(
            t.gpu_status
                .as_deref()
                .filter(|_| t.gpus.is_empty())
                .map(Device::GpuStatus),
        )
        .chain(t.adapters.iter().filter(|a| !a.up).map(Device::Net))
}

fn disk(s: &Snapshot, id: u32) -> Option<&Disk> {
    s.telemetry.disks.iter().find(|d| d.id == id)
}

fn adapter(s: &Snapshot, id: u64) -> Option<&Adapter> {
    s.telemetry.adapters.iter().find(|a| a.id == id)
}

fn gpu(s: &Snapshot, id: u64) -> Option<&Gpu> {
    s.telemetry.gpus.iter().find(|g| g.id == id)
}

fn percent(n: Option<f32>) -> Cell {
    n.map_or(Cell::Missing, Cell::Percent)
}

fn rate(n: Option<u64>) -> Cell {
    n.map_or(Cell::Missing, Cell::Rate)
}

fn frequency(mhz: Option<u32>) -> String {
    mhz.map_or_else(
        || Cell::Missing.to_string(),
        |n| format!("{:.2} GHz", f64::from(n) / 1000.),
    )
}

fn graph(
    c: &mut Surface<'_>,
    h: &History,
    r: Rect,
    color: Color,
    scale: f32,
    read: impl Fn(&Snapshot) -> Option<f32>,
) {
    grid(c, r, color);
    chart(c, r, h, color, scale, read);
    marker(c, r, h);
}

fn traffic(
    c: &mut Surface<'_>,
    h: &History,
    r: Rect,
    color: Color,
    read: impl Fn(&Snapshot) -> [Option<u64>; 2],
) -> Option<u64> {
    grid(c, r, color);
    let peak = h.frames().iter().flat_map(|s| read(s)).flatten().max();
    let scale = peak.map(|n| n.checked_next_power_of_two().unwrap_or(u64::MAX));
    if let Some(scale) = scale {
        for (i, pen) in [color, SECONDARY].into_iter().enumerate() {
            chart(c, r, h, pen, scale as f32, |s| Some(read(s)[i]? as f32));
        }
    }
    marker(c, r, h);
    scale
}

fn network(s: &Snapshot, id: u64) -> [Option<u64>; 2] {
    adapter(s, id).map_or([None; 2], |a| [a.rx_bps, a.tx_bps])
}

fn miniature(c: &mut Surface<'_>, v: &View, s: &Snapshot, row: Rect, item: Device<'_>) {
    let h = &v.history;
    let r = rect(row.x + 8, row.y + (row.h - 42) / 2, row.w / 3, 42);
    let x = r.x + r.w + 10;
    let line = |i| {
        rect(
            x,
            row.y + (row.h - 54) / 2 + i * 18,
            row.x + row.w - x - 4,
            18,
        )
    };
    let labels = |c: &mut Surface<'_>, title: &str, name: &str, value: &str| {
        c.label(line(0), title, INK, Bold, DT_LEFT);
        c.label(line(1), name, SUB, Small, DT_LEFT);
        c.label(line(2), value, SUB, Small, DT_LEFT);
    };
    match item {
        Device::Cpu => {
            graph(c, h, r, CPU, 100., |s| s.cpu);
            labels(
                c,
                "CPU",
                &percent(s.cpu).to_string(),
                &frequency(s.telemetry.cpu_mhz),
            );
        }
        Device::Memory => {
            graph(c, h, r, RAM, s.memory_total as f32, |s| {
                Some(s.memory_used as f32)
            });
            let size = format!("{} / {}", Size(s.memory_used), Size(s.memory_total));
            let used = format!(
                "{:.0}%",
                100. * s.memory_used as f64 / s.memory_total as f64
            );
            labels(c, "Memory", &size, &used);
        }
        Device::Disk(d) => {
            graph(c, h, r, DISK, 100., |s| disk(s, d.id)?.active);
            labels(
                c,
                &format!("Disk {}", d.id),
                &d.name,
                &percent(d.active).to_string(),
            );
        }
        Device::Net(a) => {
            traffic(c, h, r, NET, |s| network(s, a.id));
            if a.up {
                labels(
                    c,
                    &a.name,
                    &format!("Receive  {}", rate(a.rx_bps)),
                    &format!("Send  {}", rate(a.tx_bps)),
                );
            } else {
                labels(c, &a.name, &a.description, "Disconnected");
            }
        }
        Device::Gpu(i, g) => {
            graph(c, h, r, GPU, 100., |s| gpu(s, g.id)?.usage);
            labels(
                c,
                &format!("GPU {i}"),
                &g.name,
                &percent(g.usage).to_string(),
            );
        }
        Device::GpuStatus(_) => {
            c.label(r, "GPU", SUB, Bold, DT_CENTER);
            c.label(line(1), "Unavailable", SUB, Body, DT_LEFT);
        }
    }
}

#[derive(Default)]
pub struct Performance {
    selected: Key,
    first: usize,
    wheel_units: i32,
    logical: bool,
    page: usize,
}

struct Layout<'a> {
    s: &'a Snapshot,
    device: Device<'a>,
    index: usize,
    side: Rect,
    detail: Rect,
    count: usize,
    first: usize,
    visible: usize,
}

impl Layout<'_> {
    fn row(&self, n: usize) -> Rect {
        let r = self.side;
        let y = |i: usize| r.y + (i as i32 * r.h / self.visible as i32).min(i as i32 * 76);
        rect(
            r.x + 2,
            y(n),
            r.w - 4 - if self.count > self.visible { 12 } else { 0 },
            y(n + 1) - y(n),
        )
    }

    fn scrollbar(&self) -> Option<(Rect, Rect)> {
        if self.count <= self.visible {
            return None;
        }
        let r = self.side;
        let track = rect(r.x + r.w - 12, r.y, 12, r.h);
        let height = (r.h * self.visible as i32 / self.count as i32).max(18);
        let top = r.y + (r.h - height) * self.first as i32 / (self.count - self.visible) as i32;
        Some((track, rect(track.x + 2, top, 8, height)))
    }
}

impl Performance {
    fn layout<'a>(&self, v: &'a View) -> Option<Layout<'a>> {
        let r = v.list();
        if r.w < 560 || r.h < 264 {
            return None;
        }
        let s = v.history.current()?;
        let (index, device) = devices(s)
            .enumerate()
            .find(|(_, d)| d.key() == self.selected)
            .unwrap_or((0, Device::Cpu));
        let count = devices(s).count();
        let visible = (r.h / 64) as usize;
        let first = if device.key() == self.selected {
            self.first.min(count.saturating_sub(visible))
        } else {
            0
        };
        let side = rect(r.x, r.y, (r.w / 4).clamp(206, 268), r.h);
        let gap = (r.w / 55).clamp(10, 26);
        let detail = rect(
            side.x + side.w + gap,
            r.y + 4,
            r.w - side.w - 2 * gap,
            r.h - 10,
        );
        Some(Layout {
            s,
            device,
            index,
            side,
            detail,
            count,
            first,
            visible,
        })
    }

    pub fn paint(&self, c: &mut Surface<'_>, v: &View) {
        let Some(l) = self.layout(v) else { return };
        c.fill(rect(l.side.x + l.side.w, l.side.y, 1, l.side.h), LINE);
        if let Some((track, thumb)) = l.scrollbar() {
            c.fill(track, 0xf3f3f3);
            c.fill(thumb, 0xb6bcc2);
        }
        for (i, item) in devices(l.s).skip(l.first).take(l.visible).enumerate() {
            let r = l.row(i);
            if l.first + i == l.index {
                c.fill(r.inset(0, 1), SELECTED);
            }
            miniature(c, v, l.s, r, item);
        }
        Panel::new(&l, self).paint(c, &v.history, &l);
    }

    fn select(&mut self, item: Device<'_>) {
        if self.selected != item.key() {
            self.selected = item.key();
            self.page = 0;
        }
    }

    pub fn click(&mut self, v: &View, x: i32, y: i32) {
        let Some(l) = self.layout(v) else { return };
        self.select(l.device);
        if l.side.contains(x, y) {
            if let Some((track, thumb)) = l.scrollbar()
                && track.contains(x, y)
            {
                if y < thumb.y {
                    self.first = l.first.saturating_sub(l.visible);
                } else if y >= thumb.y + thumb.h {
                    self.first = (l.first + l.visible).min(l.count - l.visible);
                }
            } else if let Some(i) = (0..l.visible).find(|&i| l.row(i).contains(x, y))
                && let Some(item) = devices(l.s).nth(l.first + i)
            {
                self.select(item);
                self.first = l.first;
            }
        } else {
            Panel::new(&l, self).click(self, x, y);
        }
    }

    pub fn wheel(&mut self, v: &View, delta: i32) {
        let Some(l) = self.layout(v) else { return };
        self.select(l.device);
        let units = self.wheel_units.saturating_add(delta);
        self.wheel_units = units % 120;
        let step = -2 * (units / 120) as isize;
        self.first = l
            .first
            .saturating_add_signed(step)
            .min(l.count.saturating_sub(l.visible));
    }

    pub fn navigate(&mut self, v: &View, step: isize) {
        let Some(l) = self.layout(v) else { return };
        let index = l.index.saturating_add_signed(step).min(l.count - 1);
        if let Some(item) = devices(l.s).nth(index) {
            self.select(item);
            self.first = l
                .first
                .min(index)
                .max((index + 1).saturating_sub(l.visible));
        }
    }
}
