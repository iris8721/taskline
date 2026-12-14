use super::*;
use crate::render::clock;

pub(super) struct Panel {
    header: Rect,
    plots: Rect,
    stats: Rect,
    logical: bool,
    matrix: Option<Matrix>,
}

pub(super) struct Matrix {
    area: Rect,
    cols: usize,
    rows: usize,
    page: usize,
    pages: usize,
}

impl Matrix {
    pub(super) fn new(area: Rect, count: usize, page: usize, min_width: i32) -> Self {
        let max_cols = (area.w / min_width).max(1) as usize;
        let max_rows = (area.h / 52).max(1) as usize;
        let shown = count.min(max_cols * max_rows).max(1);
        let ideal = (shown as f64 * f64::from(area.w) / (2. * f64::from(area.h)))
            .sqrt()
            .round() as usize;
        let cols = (shown.div_ceil(max_rows)..=max_cols.min(shown))
            .min_by_key(|&n| n.abs_diff(ideal) + shown.next_multiple_of(n) - shown)
            .unwrap();
        let rows = shown.div_ceil(cols);
        let pages = count.div_ceil(cols * rows).max(1);
        Self {
            area,
            cols,
            rows,
            page: page.min(pages - 1),
            pages,
        }
    }

    pub(super) fn range(&self, count: usize) -> std::ops::Range<usize> {
        let size = self.cols * self.rows;
        self.page * size..((self.page + 1) * size).min(count)
    }

    pub(super) fn cell(&self, index: usize) -> Rect {
        let r = self.area;
        let col = (index % self.cols) as i32;
        let row = (index / self.cols % self.rows) as i32;
        let x = |n| r.x + n * (r.w + 8) / self.cols as i32;
        let y = |n| r.y + n * (r.h + 3) / self.rows as i32;
        rect(
            x(col),
            y(row),
            x(col + 1) - x(col) - 8,
            y(row + 1) - y(row) - 3,
        )
    }
}

fn top(r: Rect, h: i32) -> Rect {
    rect(r.x, r.y, r.w, h)
}

fn after(r: Rect, h: i32) -> Rect {
    rect(r.x, r.y + h, r.w, r.h - h)
}

fn captions(c: &mut Surface<'_>, r: Rect, title: &str, max: &str) -> Rect {
    let width = (c.text_width(max, Small) + 6).min(r.w / 2);
    c.label(rect(r.x, r.y, r.w - width, 19), title, SUB, Small, DT_LEFT);
    c.label(
        rect(r.x + r.w - width, r.y, width, 19),
        max,
        SUB,
        Small,
        DT_RIGHT,
    );
    after(r, 19)
}

fn legend(
    c: &mut Surface<'_>,
    r: Rect,
    title: &str,
    scale: Option<u64>,
    pen: Color,
    labels: [&str; 2],
) {
    captions(c, r, title, &rate(scale).to_string());
    if r.w >= 400 {
        for (i, color) in [pen, SECONDARY].into_iter().enumerate() {
            let x = r.x + 136 + i as i32 * 84;
            c.fill(rect(x, r.y + 9, 16, 2), color);
            c.label(rect(x + 21, r.y, 60, 19), labels[i], SUB, Small, DT_LEFT);
        }
    }
}

fn button(c: &mut Surface<'_>, r: Rect, text: &str, checked: bool) {
    c.fill(r, if checked { CPU } else { 0xb1b7bf });
    c.fill(r.inset(1, 1), if checked { SELECTED } else { 0xf6f6f6 });
    c.label(r, text, INK, Small, DT_CENTER);
}

impl Panel {
    pub(super) fn new(l: &Layout<'_>, state: &Performance) -> Self {
        let r = l.detail;
        let head = (r.h / 8).clamp(34, 54);
        let stats_h = (r.h / 3).clamp(90, 124);
        let header = top(r, head);
        let stats = after(r, r.h - stats_h);
        let plots = after(top(r, r.h - stats_h - 26), head);
        let logical = matches!(l.device, Device::Cpu) && state.logical;
        let matrix = match l.device {
            Device::Cpu if logical && !l.s.cores.is_empty() => Some(Matrix::new(
                after(plots, 27),
                l.s.cores.len(),
                state.page,
                84,
            )),
            Device::Gpu(_, g) if !g.engines.is_empty() => Some(Matrix::new(
                after(top(plots, plots.h * 2 / 3), 27),
                g.engines.len(),
                state.page,
                148,
            )),
            _ => None,
        };
        Self {
            header,
            plots,
            stats,
            logical,
            matrix,
        }
    }

    pub(super) fn modes(&self) -> [Rect; 2] {
        let r = self.plots;
        [rect(r.x, r.y, 70, 23), rect(r.x + 69, r.y, 134, 23)]
    }

    pub(super) fn paging(&self) -> [Rect; 3] {
        let r = self.plots;
        let x = r.x + r.w - 119;
        [
            rect(x, r.y, 24, 23),
            rect(x + 24, r.y, 71, 23),
            rect(x + 95, r.y, 24, 23),
        ]
    }

    pub(super) fn click(&self, state: &mut Performance, x: i32, y: i32) {
        if state.selected == Key::Cpu {
            let [overall, logical] = self.modes();
            if overall.contains(x, y) || logical.contains(x, y) {
                state.logical = logical.contains(x, y);
                state.page = 0;
                return;
            }
        }
        if let Some(m) = &self.matrix {
            let [prev, _, next] = self.paging();
            if prev.contains(x, y) && m.page > 0 {
                state.page = m.page - 1;
            } else if next.contains(x, y) && m.page + 1 < m.pages {
                state.page = m.page + 1;
            }
        }
    }

    fn title(&self, c: &mut Surface<'_>, name: &str, model: &str) {
        let r = self.header;
        let w = (name.len() as i32 * 16 + 12).min(r.w / 2);
        c.label(rect(r.x, r.y, w, r.h), name, INK, Heading, DT_LEFT);
        c.label(
            rect(r.x + w, r.y + 4, r.w - w, r.h - 4),
            model.trim(),
            INK,
            Body,
            DT_RIGHT,
        );
    }

    fn toolbar(&self, c: &mut Surface<'_>, cpu: bool) {
        if cpu {
            let [overall, logical] = self.modes();
            button(c, overall, "Overall", !self.logical);
            button(c, logical, "Logical processors", self.logical);
        } else {
            c.label(
                top(self.plots, 23),
                "Engine utilization",
                SUB,
                Small,
                DT_LEFT,
            );
        }
        if let Some(m) = &self.matrix
            && m.pages > 1
        {
            let [prev, label, next] = self.paging();
            if m.page > 0 {
                button(c, prev, "<", false);
            }
            if m.page + 1 < m.pages {
                button(c, next, ">", false);
            }
            c.label(
                label,
                &format!("{} / {}", m.page + 1, m.pages),
                SUB,
                Small,
                DT_CENTER,
            );
        } else {
            c.label(top(self.plots, 23), "100%", SUB, Small, DT_RIGHT);
        }
    }

    pub(super) fn paint(&self, c: &mut Surface<'_>, h: &History, l: &Layout<'_>) {
        let s = l.s;
        match l.device {
            Device::Cpu => self.cpu(c, h, s),
            Device::Memory => self.memory(c, h, s),
            Device::Disk(d) => self.storage(c, h, d),
            Device::Net(a) => self.adapter(c, h, a),
            Device::Gpu(i, g) => self.graphics(c, h, i, g, s.telemetry.gpu_status.as_deref()),
            Device::GpuStatus(status) => {
                self.title(c, "GPU", "");
                c.label(top(self.plots, 24), status, SUB, Body, DT_LEFT);
                return;
            }
        }
        let frames = h.frames();
        let first = &frames[0];
        let last = frames.back().unwrap();
        let axis_y = if matches!(l.device, Device::Memory) {
            self.stats.y - 75
        } else {
            self.stats.y - 26
        };
        let axis = rect(self.plots.x, axis_y, self.plots.w, 20);
        if h.reviewing() {
            c.label(axis, &clock(first.clock_ms), SUB, Small, DT_LEFT);
            c.label(axis, &clock(s.clock_ms), INK, Bold, DT_CENTER);
            c.label(axis, &clock(last.clock_ms), SUB, Small, DT_RIGHT);
        } else {
            let span = last.at_ms - first.at_ms;
            let label = if span < 10_000 {
                format!("{:.1} seconds", span as f64 / 1000.)
            } else {
                format!("{} seconds", span / 1000)
            };
            c.label(axis, &label, SUB, Small, DT_LEFT);
            c.label(axis, "Now", SUB, Small, DT_RIGHT);
        }
    }

    fn summary(
        &self,
        c: &mut Surface<'_>,
        main: [(&str, String, Color); 4],
        facts: &[(&str, String)],
    ) {
        let r = self.stats;
        let w = (r.w * 27 / 100).min(232);
        for (i, (name, value, color)) in main.into_iter().enumerate() {
            let x = r.x + i as i32 % 2 * w;
            let y = r.y + i as i32 / 2 * (r.h / 2);
            let face = if value.len() as i32 * 14 <= w - 6 && r.h >= 98 {
                Heading
            } else {
                Body
            };
            c.label(rect(x, y, w - 6, 18), name, color, Small, DT_LEFT);
            c.label(
                rect(x, y + 17, w - 6, r.h / 2 - 17),
                &value,
                INK,
                face,
                DT_LEFT,
            );
        }
        let x = r.x + 2 * w;
        let width = (r.w - 2 * w).min(430);
        let step = (r.h / 5).min(23);
        for (i, (name, value)) in facts.iter().enumerate() {
            let y = r.y + i as i32 * step;
            let label = (width * 43 / 100).min(144);
            c.label(rect(x, y, label - 4, step), name, SUB, Small, DT_LEFT);
            c.label(
                rect(x + label, y, width - label, step),
                value,
                INK,
                Small,
                DT_LEFT,
            );
        }
    }

    fn cpu(&self, c: &mut Surface<'_>, h: &History, s: &Snapshot) {
        let t = &s.telemetry;
        self.title(c, "CPU", &t.cpu_name);
        self.toolbar(c, true);
        if let Some(m) = &self.matrix {
            for i in m.range(s.cores.len()) {
                let r = captions(
                    c,
                    m.cell(i),
                    &format!("#{i}"),
                    &format!("{:.0}%", s.cores[i]),
                );
                graph(c, h, r, CPU, 100., |s| s.cores.get(i).copied());
            }
        } else if self.logical {
            c.label(
                after(self.plots, 27),
                "Logical processor counters unavailable",
                SUB,
                Body,
                DT_CENTER,
            );
        } else {
            graph(c, h, after(self.plots, 27), CPU, 100., |s| s.cpu);
        }
        let (threads, handles) = s.processes.iter().fold((0_u64, 0_u64), |(t, h), p| {
            (t + u64::from(p.threads), h + u64::from(p.handles))
        });
        let up = t.uptime_ms / 1000;
        self.summary(
            c,
            [
                ("Utilization", percent(s.cpu).to_string(), SUB),
                ("Speed", frequency(t.cpu_mhz), SUB),
                ("Processes", s.processes.len().to_string(), SUB),
                ("Threads", threads.to_string(), SUB),
            ],
            &[
                (
                    "Logical processors",
                    optional((!s.cores.is_empty()).then_some(s.cores.len()), |n| {
                        n.to_string()
                    }),
                ),
                ("Handles", handles.to_string()),
                (
                    "Up time",
                    optional((t.uptime_ms > 0).then_some(up), |n| {
                        format!(
                            "{}:{:02}:{:02}:{:02}",
                            n / 86400,
                            n / 3600 % 24,
                            n / 60 % 60,
                            n % 60
                        )
                    }),
                ),
                (
                    "Sample interval",
                    optional((t.interval_ms > 0).then_some(t.interval_ms), |n| {
                        format!("{n} ms")
                    }),
                ),
            ],
        );
    }

    fn memory(&self, c: &mut Surface<'_>, h: &History, s: &Snapshot) {
        let mem = s.telemetry.memory.as_ref();
        let installed = mem.and_then(|m| m.installed);
        let name = installed.map_or_else(
            || format!("{} usable", Size(s.memory_total)),
            |n| format!("{} installed", Size(n)),
        );
        self.title(c, "Memory", &name);
        let plots = self.plots;
        let r = captions(
            c,
            top(plots, plots.h - 49),
            "Memory usage",
            &Size(s.memory_total).to_string(),
        );
        graph(c, h, r, RAM, s.memory_total as f32, |s| {
            Some(s.memory_used as f32)
        });
        let composition = rect(plots.x, self.stats.y - 53, plots.w, 46);
        let r = captions(c, composition, "Memory composition", "In use / Available");
        c.fill(r, RAM);
        let r = r.inset(1, 1);
        c.fill(r, 0xffffff);
        let part = s.memory_used as f64 / s.memory_total as f64;
        let used = (r.w as f64 * part).round() as i32;
        let busy = rect(r.x, r.y, used, r.h);
        let free = rect(r.x + used, r.y, r.w - used, r.h);
        c.fill(busy, 0xe4d6f4);
        for (region, fraction) in [(busy, part), (free, 1. - part)] {
            if region.w >= 48 {
                c.label(
                    region,
                    &format!("{:.0}%", 100. * fraction),
                    INK,
                    Small,
                    DT_CENTER,
                );
            }
        }
        if used > 0 && used < r.w {
            c.fill(rect(r.x + used, r.y, 1, r.h), RAM);
        }
        self.summary(
            c,
            [
                ("In use", Size(s.memory_used).to_string(), RAM),
                (
                    "Available",
                    Size(s.memory_total - s.memory_used).to_string(),
                    SUB,
                ),
                ("Cached", bytes(mem.map(|m| m.cache)), SUB),
                (
                    "Hardware reserved",
                    bytes(installed.and_then(|n| n.checked_sub(s.memory_total))),
                    SUB,
                ),
            ],
            &[
                (
                    "Committed",
                    optional(mem, |m| format!("{} / {}", Size(m.commit), Size(m.limit))),
                ),
                ("Paged pool", bytes(mem.map(|m| m.paged))),
                ("Non-paged pool", bytes(mem.map(|m| m.nonpaged))),
                (
                    "Speed",
                    optional(mem.and_then(|m| m.speed_mt), |n| format!("{n} MT/s")),
                ),
                (
                    "Slots used",
                    optional(mem.and_then(|m| m.slots), |(used, total)| {
                        format!("{used} of {total}")
                    }),
                ),
            ],
        );
    }

    fn storage(&self, c: &mut Surface<'_>, h: &History, d: &Disk) {
        self.title(c, &format!("Disk {}", d.id), &d.name);
        let split = self.plots.h * 3 / 5;
        let r = captions(c, top(self.plots, split - 4), "Active time", "100%");
        graph(c, h, r, DISK, 100., |s| disk(s, d.id)?.active);
        let r = after(self.plots, split);
        let scale = traffic(c, h, after(r, 19), DISK, |s| {
            disk(s, d.id).map_or([None; 2], |d| [d.read_bps, d.write_bps])
        });
        legend(c, r, "Disk transfer rate", scale, DISK, ["Read", "Write"]);
        self.summary(
            c,
            [
                ("Active time", percent(d.active).to_string(), SUB),
                (
                    "Avg. response time",
                    optional(d.latency_ms, |n| format!("{n:.2} ms")),
                    SUB,
                ),
                ("Read speed", rate(d.read_bps).to_string(), DISK),
                ("Write speed", rate(d.write_bps).to_string(), SECONDARY),
            ],
            &[
                ("Capacity", bytes(d.capacity)),
                ("Queue length", optional(d.queue, |n| format!("{n:.2}"))),
            ],
        );
    }

    fn adapter(&self, c: &mut Surface<'_>, h: &History, a: &Adapter) {
        self.title(c, "Network", &a.description);
        let scale = traffic(c, h, after(self.plots, 19), NET, |s| network(s, a.id));
        legend(c, self.plots, "Throughput", scale, NET, ["Receive", "Send"]);
        self.summary(
            c,
            [
                ("Receive", rate(a.rx_bps).to_string(), NET),
                ("Send", rate(a.tx_bps).to_string(), SECONDARY),
                ("Errors", a.errors.to_string(), SUB),
                ("Discarded packets", a.discarded.to_string(), SUB),
            ],
            &[
                ("Adapter", a.name.to_string()),
                (
                    "Status",
                    if a.up { "Connected" } else { "Disconnected" }.into(),
                ),
                (
                    "Link speed",
                    rate((a.link_bps > 0).then_some(a.link_bps)).to_string(),
                ),
            ],
        );
    }

    fn graphics(&self, c: &mut Surface<'_>, h: &History, i: usize, g: &Gpu, status: Option<&str>) {
        self.title(c, &format!("GPU {i}"), &g.name);
        let split = self.plots.h * 2 / 3;
        if let Some(m) = &self.matrix {
            self.toolbar(c, false);
            let range = m.range(g.engines.len());
            for (i, (engine, value)) in g
                .engines
                .iter()
                .enumerate()
                .take(range.end)
                .skip(range.start)
            {
                let r = captions(c, m.cell(i), engine, &format!("{value:.0}%"));
                graph(c, h, r, GPU, 100., |s| {
                    gpu(s, g.id)?.engines.get(engine).copied()
                });
            }
        } else {
            let r = captions(c, top(self.plots, split), "Utilization", "100%");
            graph(c, h, r, GPU, 100., |s| gpu(s, g.id)?.usage);
            if g.usage.is_none() {
                c.label(
                    r.inset(6, 0),
                    status.unwrap_or("Engine counters unavailable"),
                    SUB,
                    Body,
                    DT_CENTER,
                );
            }
        }
        let r = after(self.plots, split + 3);
        let w = (r.w - 12) / 2;
        for (i, label, limit) in [
            (0, "Dedicated memory", g.capacity),
            (1, "Shared memory", g.shared_limit),
        ] {
            let read = |s: &Snapshot| {
                let g = gpu(s, g.id)?;
                if i == 0 { g.dedicated } else { g.shared }
            };
            let scale = limit
                .filter(|&n| n > 0)
                .or_else(|| h.frames().iter().filter_map(|s| read(s)).max());
            let tile = rect(r.x + i * (w + 12), r.y, w, r.h);
            let r = captions(c, tile, label, &bytes(scale));
            graph(c, h, r, GPU, scale.unwrap_or(1) as f32, |s| {
                Some(read(s)? as f32)
            });
        }
        self.summary(
            c,
            [
                ("Utilization", percent(g.usage).to_string(), SUB),
                (
                    "GPU memory",
                    bytes(
                        g.dedicated
                            .zip(g.shared)
                            .and_then(|(a, b)| a.checked_add(b)),
                    ),
                    SUB,
                ),
                ("Dedicated memory", bytes(g.dedicated), SUB),
                ("Shared memory", bytes(g.shared), SUB),
            ],
            &[
                ("Dedicated limit", bytes(g.capacity)),
                ("Shared limit", bytes(g.shared_limit)),
            ],
        );
    }
}

fn optional<T>(value: Option<T>, format: impl FnOnce(T) -> String) -> String {
    value.map_or_else(|| Cell::Missing.to_string(), format)
}

fn bytes(value: Option<u64>) -> String {
    value.map_or(Cell::Missing, Cell::Bytes).to_string()
}
