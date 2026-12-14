use crate::{
    draw::{Rect, rect},
    history::History,
    report::{Key, Order, Report},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(usize)]
pub enum Tab {
    #[default]
    Processes,
    Performance,
    Apps,
    Startup,
    Services,
}
impl Tab {
    pub const ALL: [Tab; 5] = [
        Self::Processes,
        Self::Performance,
        Self::Apps,
        Self::Startup,
        Self::Services,
    ];
    pub fn text(self) -> &'static str {
        match self {
            Self::Processes => "Processes",
            Self::Performance => "Performance",
            Self::Apps => "App history",
            Self::Startup => "Startup",
            Self::Services => "Services",
        }
    }
    pub fn historical(self) -> bool {
        matches!(self, Self::Processes | Self::Performance | Self::Apps)
    }
}

pub const TOP: i32 = 44;
pub const STATUS: i32 = 26;
pub const DETAILS: i32 = 108;

#[derive(Default)]
pub struct Page {
    pub selected: Option<Key>,
    pub query: String,
    pub order: Option<Order>,
}

#[derive(Default)]
pub struct View {
    pub w: i32,
    pub h: i32,
    pub history: History,
    pub tab: Tab,
    pub pages: [Page; 5],
    pub report: Report,
    pub hover_row: Option<usize>,
    pub timeline: bool,
    pub status: String,
    pub error: Option<String>,
    pub busy: bool,
}
impl View {
    pub fn page(&self) -> &Page {
        &self.pages[self.tab as usize]
    }
    pub fn page_mut(&mut self) -> &mut Page {
        &mut self.pages[self.tab as usize]
    }
    pub fn order(&self) -> Order {
        self.page().order.unwrap_or(match self.tab {
            Tab::Processes => Order {
                column: 2,
                ascending: false,
            },
            Tab::Apps => Order {
                column: 1,
                ascending: false,
            },
            _ => Order {
                column: 0,
                ascending: true,
            },
        })
    }
    pub fn sort(&mut self, n: usize) {
        if let Some(column) = self.report.columns.get(n) {
            let old = self.order();
            self.page_mut().order = Some(Order {
                column: n,
                ascending: if n == old.column {
                    !old.ascending
                } else {
                    !column.right
                },
            });
        }
    }
    pub fn inspecting(&self) -> bool {
        self.tab == Tab::Processes && matches!(self.page().selected, Some(Key::Process(_)))
    }
    pub fn timeline_open(&self) -> bool {
        self.tab.historical() && (self.timeline || self.history.reviewing())
    }
    pub fn bottom(&self) -> i32 {
        self.h - STATUS - if self.timeline_open() { 81 } else { 0 }
    }
    pub fn list(&self) -> Rect {
        rect(
            8,
            TOP,
            self.w - 16,
            self.bottom() - TOP - 6 - if self.inspecting() { DETAILS } else { 0 },
        )
    }
    pub fn graph(&self) -> Rect {
        rect(15, self.h - STATUS - 60, self.w - 30, 39)
    }
    pub fn seek(&mut self, x: i32) {
        let r = self.graph().inset(1, 1);
        let index = self
            .history
            .nearest(f64::from(x - r.x) / f64::from(r.w - 1));
        self.history.seek(index);
    }
    pub fn live(&mut self) {
        if self.history.file().is_some() {
            self.pages[Tab::Processes as usize].selected = None;
        }
        self.history.resume();
    }
}
