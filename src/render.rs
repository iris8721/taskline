use crate::{
    draw::{Color, Face::*, Rect, Surface, rect},
    history::History,
    model::Snapshot,
    report::{Cell, Key, Size},
    view::{DETAILS, STATUS, Tab, View},
};
use std::{borrow::Cow, fmt::Write};
use windows_sys::Win32::{
    Foundation::{FILETIME, SYSTEMTIME},
    Graphics::Gdi::{DT_CENTER, DT_LEFT, DT_RIGHT},
    System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
};

pub const CPU: Color = 0x1686b5;
pub const RAM: Color = 0x875ab8;
pub const INK: Color = 0x152538;
pub const SUB: Color = 0x505b66;
pub const LINE: Color = 0xd9dee2;

pub fn clock(ms: u64) -> String {
    let ticks = ms.saturating_mul(10000).saturating_add(116444736000000000);
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    // SAFETY: distinct initialized time structures; null requests the local time zone.
    unsafe {
        if FileTimeToSystemTime(&file, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            return "--:--:--".into();
        }
    }
    format!(
        "{:02}:{:02}:{:02}",
        local.wHour, local.wMinute, local.wSecond
    )
}

fn position(r: Rect, h: &History) -> impl Fn(&Snapshot) -> i32 {
    let frames = h.frames();
    let first = frames[0].at_ms;
    let span = frames.back().unwrap().at_ms - first;
    let pixels_per_ms = f64::from(r.w - 1) / span.max(1) as f64;
    move |s| {
        if span == 0 {
            r.x + r.w - 1
        } else {
            r.x + ((s.at_ms - first) as f64 * pixels_per_ms).round() as i32
        }
    }
}

pub fn grid(c: &Surface<'_>, r: Rect, color: Color) {
    c.fill(r, color);
    c.fill(r.inset(1, 1), 0xffffff);
    let interval = (r.h / 4).clamp(10, 24);
    for n in (interval..r.w - 1).step_by(interval as usize) {
        c.fill(rect(r.x + n, r.y + 1, 1, r.h - 2), 0xe4edf2);
    }
    for n in (interval..r.h - 1).step_by(interval as usize) {
        c.fill(rect(r.x + 1, r.y + n, r.w - 2, 1), 0xe4edf2);
    }
}

pub fn chart(
    c: &mut Surface<'_>,
    r: Rect,
    h: &History,
    color: Color,
    scale: f32,
    measure: impl Fn(&Snapshot) -> Option<f32>,
) {
    let values = h.frames().iter().map(|s| (s.as_ref(), measure(s)));
    plot(c, r, h, color, scale, values);
}

fn plot<'a>(
    c: &mut Surface<'_>,
    r: Rect,
    h: &History,
    color: Color,
    scale: f32,
    values: impl Iterator<Item = (&'a Snapshot, Option<f32>)>,
) {
    let r = r.inset(1, 1);
    let x = position(r, h);
    let scale = scale.max(0.001);
    let y = |v: f32| r.y + r.h - 1 - ((v / scale).clamp(0., 1.) * (r.h - 2) as f32).round() as i32;
    let mut points = values.map(|(s, value)| value.map(|v| (x(s), y(v))));
    while let Some(first) = points.find_map(|p| p) {
        let mut last = first;
        c.line(
            color,
            std::iter::once(first).chain(points.by_ref().map_while(|p| p).inspect(|p| last = *p)),
        );
        c.fill(rect(last.0 - 1, last.1 - 1, 3, 3), color);
    }
}

pub fn marker(c: &Surface<'_>, r: Rect, h: &History) {
    if h.reviewing()
        && let Some(s) = h.current()
    {
        let x = position(r.inset(1, 1), h)(s);
        c.fill(rect(x, r.y, 1, r.h), 0x223344);
        c.fill(rect(x - 2, r.y, 5, 3), 0x223344);
    }
}

fn timeline(c: &mut Surface<'_>, v: &View, s: &Snapshot) {
    let r = v.graph();
    let h = &v.history;
    c.label(
        rect(15, r.y - 20, 200, 19),
        "CPU utilization",
        CPU,
        Small,
        DT_LEFT,
    );
    c.label(
        rect(124, r.y - 20, 150, 19),
        "Physical memory",
        RAM,
        Small,
        DT_LEFT,
    );
    let caption = if let Some(name) = h.file() {
        name
    } else if h.reviewing() {
        "Paused"
    } else {
        "Drag to review"
    };
    c.label(
        rect(280, r.y - 20, v.w - 295, 19),
        caption,
        INK,
        Small,
        DT_RIGHT,
    );
    grid(c, r, LINE);
    chart(c, r, h, RAM, 100., |s| {
        Some(s.memory_used as f32 / s.memory_total as f32 * 100.)
    });
    chart(c, r, h, CPU, 100., |s| s.cpu);
    marker(c, r, h);
    c.label(
        rect(15, r.y + r.h, 140, 20),
        &clock(h.frames()[0].clock_ms),
        SUB,
        Small,
        DT_LEFT,
    );
    c.label(
        rect(v.w - 160, r.y + r.h, 145, 20),
        &clock(h.frames().back().unwrap().clock_ms),
        SUB,
        Small,
        DT_RIGHT,
    );
    if h.reviewing() {
        c.label(
            rect(150, r.y + r.h, v.w - 300, 20),
            &clock(s.clock_ms),
            INK,
            Bold,
            DT_CENTER,
        );
    }
}

fn inspect(c: &mut Surface<'_>, v: &View, s: &Snapshot) {
    let Some(Key::Process(id)) = v.page().selected.as_ref() else {
        return;
    };
    let y = v.bottom() - DETAILS;
    let frames = v.history.frames();
    let samples: Vec<_> = frames.iter().map(|frame| frame.get(*id)).collect();
    let current = samples[v.history.index()];
    let last = frames
        .iter()
        .zip(&samples)
        .rev()
        .find_map(|(s, p)| p.map(|p| (s, p)));
    c.fill(rect(9, y, v.w - 18, DETAILS - 5), 0xffffff);
    c.label(
        rect(20, y + 8, 198, 22),
        last.map_or("Outside history", |(_, p)| p.name.as_ref()),
        INK,
        Bold,
        DT_LEFT,
    );
    c.label(
        rect(20, y + 31, 198, 21),
        &format!("PID {}", id.pid),
        SUB,
        Small,
        DT_LEFT,
    );
    let info = if let Some(p) = current {
        format!("Parent {}    {} threads", p.parent_pid, p.threads)
    } else if let Some((f, _)) = last.filter(|(f, _)| f.at_ms < s.at_ms) {
        format!("Last seen {}", clock(f.clock_ms))
    } else {
        "Not running at this time".into()
    };
    c.label(rect(20, y + 54, 196, 22), &info, SUB, Small, DT_LEFT);
    let width = (v.w - 226) / 3;
    for (i, label, color, value) in [
        (
            0,
            "CPU",
            CPU,
            current.and_then(|p| p.cpu).map(Cell::Percent),
        ),
        (
            1,
            "Working set",
            RAM,
            current.map(|p| Cell::Bytes(p.memory)),
        ),
        (
            2,
            "I/O",
            0x388520,
            current.and_then(|p| Some(Cell::Rate(p.read_bps?.saturating_add(p.write_bps?)))),
        ),
    ] {
        let r = rect(219 + i * width, y + 31, width - 12, 60);
        c.label(rect(r.x, y + 4, r.w, 26), label, SUB, Small, DT_LEFT);
        c.label(
            rect(r.x, y + 4, r.w, 26),
            &value.unwrap_or(Cell::Missing).to_string(),
            INK,
            Small,
            DT_RIGHT,
        );
        grid(c, r, color);
        let values = samples.iter().map(|sample| {
            let p = (*sample)?;
            match i {
                0 => p.cpu,
                1 => Some(p.memory as f32),
                _ => Some(p.read_bps?.saturating_add(p.write_bps?) as f32),
            }
        });
        let peak = values.clone().flatten().fold(1., f32::max);
        let points = frames.iter().map(|s| s.as_ref()).zip(values);
        plot(c, r, &v.history, color, peak, points);
        marker(c, r, &v.history);
    }
}

fn status<'a>(c: &mut Surface<'_>, v: &'a View, s: &Snapshot, interval: u64) -> Cow<'a, str> {
    if let Some(error) = &v.error {
        return Cow::Borrowed(error);
    }
    if let Some(row) = v.hover_row.and_then(|i| v.report.rows.get(i)) {
        if let Some(note) = row.gpu_note() {
            return Cow::Owned(format!("{}      {note}", row.cells[0]));
        }
        if let Some(mark) = &row.highlight {
            let why = if matches!(row.key, Key::Group(_)) {
                "Matching group member"
            } else {
                "Highlight"
            };
            return Cow::Owned(format!("{}      {why}: {}", row.cells[0], mark.reason));
        }
    }
    if !v.status.is_empty() {
        return Cow::Borrowed(&v.status);
    }
    if v.tab == Tab::Processes
        && let Some(selected) = &v.page().selected
        && let Some(row) = v.report.rows.iter().find(|row| &row.key == selected)
        && let Some(note) = row.gpu_note()
    {
        return Cow::Borrowed(note);
    }

    let mut label = String::with_capacity(96);
    if v.history.reviewing() && v.tab.historical() {
        let _ = write!(label, "{}     ", clock(s.clock_ms));
    }
    let cpu = s.cpu.map_or(Cell::Missing, Cell::Percent);
    let _ = write!(
        label,
        "{} processes      CPU {cpu}      Memory {} of {}",
        s.processes.len(),
        Size(s.memory_used),
        Size(s.memory_total)
    );
    if interval != 0 {
        let _ = write!(label, "      {interval} ms");
    }
    if v.tab == Tab::Processes
        && let Some(warning) = s
            .telemetry
            .network_status
            .as_deref()
            .or(s.telemetry.gpu_status.as_deref())
    {
        if c.text_width(&label, Small) + c.text_width(warning, Small) > v.w - 336 {
            label.clear();
            let _ = write!(label, "{} processes    CPU {cpu}", s.processes.len());
        }
        label.push_str("      ");
        label.push_str(warning);
    }
    Cow::Owned(label)
}

pub fn paint(c: &mut Surface<'_>, v: &View, interval: u64) {
    c.fill(rect(0, 0, v.w + 1, v.h + 1), 0xf0f0f0);
    if let Some(s) = v.history.current() {
        if v.timeline_open() {
            timeline(c, v, s);
        }
        if v.inspecting() {
            inspect(c, v, s);
        }
        let label = status(c, v, s, interval);
        c.label(
            rect(11, v.h - STATUS, v.w - 304, STATUS),
            &label,
            if v.error.is_some() { 0x9c2900 } else { INK },
            Small,
            DT_LEFT,
        );
    } else {
        c.label(
            rect(12, v.h - STATUS, v.w - 300, STATUS),
            v.error
                .as_deref()
                .unwrap_or("Reading performance counters..."),
            INK,
            Small,
            DT_LEFT,
        );
    }
    if v.tab == Tab::Performance {
        c.fill(v.list(), 0xffffff);
    }
}
