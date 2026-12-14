#![windows_subsystem = "windows"]

mod apps;
mod classify;
mod desktop;
mod draw;
mod files;
mod gpu;
mod hardware;
mod highlight;
mod highlight_panel;
mod history;
mod icon_store;
mod list;
mod management;
mod model;
mod pdh;
mod performance;
mod preferences;
mod process;
mod process_table;
mod recording;
mod render;
mod report;
mod sampler;
mod schedule;
mod search;
mod services;
mod shell;
mod startup;
mod telemetry;
mod traffic;
mod view;

use draw::{Fonts, Scale, Surface};
use management::{Inventory, context};
use model::Snapshot;
use preferences::Preferences;
use process_table::{Browser, Mode};
use recording::Capture;
use report::{Key, Report};
use schedule::Request;
use search::Query;
use shell::*;
use std::{
    cell::RefCell,
    io,
    ptr::{null, null_mut},
    sync::{Arc, mpsc},
    thread,
};
use view::{Tab, View};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{Controls::EM_SETSEL, HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    core::w,
};

const UPDATE: u32 = WM_APP + 1;
const COMMAND: u32 = WM_APP + 2;
const FIRST: u32 = 151;
const DEFAULT_ACTION: u32 = 152;
const EXPIRY_TIMER: usize = 1;

enum Event {
    Sample(io::Result<Arc<Snapshot>>),
    Saved(io::Result<()>, String),
    Loaded(io::Result<Capture>, String),
    Services(io::Result<Vec<services::Entry>>),
    Startup(io::Result<Vec<startup::Entry>>),
    Changed(io::Result<()>),
}

#[derive(Clone)]
struct Sender {
    window: usize,
    channel: mpsc::SyncSender<Event>,
}

impl Sender {
    fn send(&self, event: Event) -> bool {
        if self.channel.send(event).is_err() {
            return false;
        }
        // SAFETY: only a wake-up is posted; no pointers or payloads cross the message queue.
        unsafe { PostMessageW(self.window as HWND, UPDATE, 0, 0) != 0 }
    }
}

struct Window {
    hwnd: HWND,
    view: View,
    scale: Scale,
    fonts: Fonts,
    controls: Controls,
    list: list::List,
    icons: process::Icons,
    prefs: Preferences,
    ledger: apps::Ledger,
    performance: performance::Performance,
    inventory: Inventory,
    browser: Browser,
    query: Query,
    commands: bool,
    drag: bool,
    minimized: bool,
    sender: Sender,
    events: mpsc::Receiver<Event>,
    requests: mpsc::Sender<Request>,
    sampler: thread::JoinHandle<()>,
    file_thread: Option<thread::JoinHandle<()>>,
    operation: Option<thread::JoinHandle<()>>,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
}

fn with_window<T>(f: impl FnOnce(&mut Window) -> T) -> Option<T> {
    WINDOW.with(|window| window.try_borrow_mut().ok()?.as_mut().map(f))
}

fn invalidate(hwnd: HWND) {
    // SAFETY: the client is fully drawn on WM_PAINT; no stored update rectangle.
    unsafe {
        InvalidateRect(hwnd, null(), 0);
    }
}

impl Window {
    fn new(hwnd: HWND, scale: Scale, controls: Controls) -> io::Result<Self> {
        let (channel, events) = mpsc::sync_channel(8);
        let (requests, rx) = mpsc::channel();
        let sender = Sender {
            window: hwnd as usize,
            channel,
        };
        let worker = sender.clone();
        let prefs = Preferences::load();
        let _ = requests.send(Request::Speed(prefs.speed));
        let sampler = thread::Builder::new()
            .name("Taskline sampler".into())
            .spawn(move || schedule::collect(worker, rx))?;
        let fonts = Fonts::new(scale);
        controls.font(&fonts);
        let list = list::List::new(controls.list);
        let icons = process::Icons::new(controls.list);
        let browser = Browser::new(highlight::Palette::compile(&prefs.highlighting));
        let mut win = Self {
            hwnd,
            view: View {
                timeline: prefs.timeline,
                ..Default::default()
            },
            scale,
            fonts,
            controls,
            list,
            icons,
            prefs,
            sampler,
            ledger: Default::default(),
            performance: Default::default(),
            inventory: Default::default(),
            browser,
            query: Default::default(),
            commands: false,
            drag: false,
            minimized: false,
            sender,
            events,
            requests,
            file_thread: None,
            operation: None,
        };
        win.resize(false);
        win.rebuild();
        if let Some(path) = std::env::args_os().nth(1) {
            win.transfer(path.into(), None);
        }
        Ok(win)
    }
    fn shutdown(self) {
        let _ = self.requests.send(Request::Stop);
        // A full queue must not keep a worker blocked in send while we join it.
        drop(self.events);
        let _ = self.sampler.join();
        if let Some(worker) = self.file_thread {
            let _ = worker.join();
        }
        if let Some(worker) = self.operation {
            let _ = worker.join();
        }
    }
    fn resize(&mut self, minimized: bool) {
        let restored = self.minimized && !minimized;
        if self.minimized != minimized {
            self.minimized = minimized;
            let _ = self.requests.send(Request::Minimized(minimized));
        }
        if minimized {
            return;
        }
        // SAFETY: the window and its child controls are alive on this thread.
        unsafe {
            let mut r = RECT::default();
            GetClientRect(self.hwnd, &mut r);
            let scale = Scale(GetDpiForWindow(self.hwnd).max(96) as i32);
            let changed = scale.0 != self.scale.0;
            if changed {
                self.prefs
                    .capture(self.controls.list, &self.view, self.scale);
                let fonts = Fonts::new(scale);
                self.controls.font(&fonts);
                self.icons.rescale(self.controls.list);
                self.fonts = fonts;
                self.scale = scale;
            }
            self.view.w = scale.units(r.right);
            self.view.h = scale.units(r.bottom);
            if changed {
                self.rebuild();
            } else {
                self.controls.layout(&self.view, self.scale);
            }
            if restored {
                self.refresh(false);
            }
        }
    }
    fn draw(&self, dc: HDC) {
        let mut bounds = RECT::default();
        // SAFETY: the window is alive throughout WM_PAINT or WM_PRINTCLIENT.
        unsafe {
            GetClientRect(self.hwnd, &mut bounds);
        }
        if bounds.right <= 0 || bounds.bottom <= 0 {
            return;
        }
        if let Ok(mut c) = Surface::new(dc, bounds.right, bounds.bottom, self.scale, &self.fonts) {
            let interval = self
                .view
                .history
                .current()
                .map_or(0, |s| s.telemetry.interval_ms);
            render::paint(&mut c, &self.view, interval);
            if self.view.tab == Tab::Performance {
                self.performance.paint(&mut c, &self.view);
            }
            c.present(dc, bounds.right, bounds.bottom);
        }
    }
    fn tab(&mut self, tab: Tab) {
        if tab == self.view.tab {
            return;
        }
        self.prefs
            .capture(self.controls.list, &self.view, self.scale);
        self.view.tab = tab;
        self.view.hover_row = None;
        self.view.error = None;
        self.view.status.clear();
        set_text(self.controls.edit, &self.view.page().query);
        self.query = Query::parse(&self.view.page().query);
        self.refresh_inventory(true);
        self.rebuild();
        // SAFETY: focus goes to a visible child of the current top-level window.
        unsafe {
            SetFocus(if tab == Tab::Performance {
                self.hwnd
            } else {
                self.controls.list
            });
        }
    }
    fn cycle(&mut self, back: bool) {
        let len = Tab::ALL.len();
        let offset = if back { len - 1 } else { 1 };
        self.tab(Tab::ALL[(self.view.tab as usize + offset) % len]);
    }
    fn input(&mut self) {
        let mut buf = [0u16; 513];
        // SAFETY: this count includes the terminator and matches the edit limit.
        let n = unsafe { GetWindowTextW(self.controls.edit, buf.as_mut_ptr(), buf.len() as i32) };
        let text = String::from_utf16_lossy(&buf[..n as usize]);
        self.query = Query::parse(&text);
        self.view.page_mut().query = text;
        self.refresh(true);
    }
    fn go_live(&mut self) {
        if self.view.history.file().is_some() {
            self.icons.set_recording(None);
            self.browser.collapsed.clear();
        }
        self.view.live();
    }

    fn escape(&mut self) {
        if !self.view.page().query.is_empty() {
            set_text(self.controls.edit, "");
            self.input();
        } else {
            if self.view.page_mut().selected.take().is_none() {
                self.go_live();
            }
            self.controls.layout(&self.view, self.scale);
            self.refresh(false);
        }
        // SAFETY: the edit is not the focus destination after escape.
        unsafe {
            SetFocus(if self.view.tab == Tab::Performance {
                self.hwnd
            } else {
                self.controls.list
            });
        }
    }
    fn select(&mut self, index: usize) {
        if let Some(key) = self.view.report.rows.get(index).map(|row| row.key.clone()) {
            let old = self.view.inspecting();
            self.view.page_mut().selected = Some(key);
            if self.view.inspecting() != old {
                self.controls.layout(&self.view, self.scale);
            }
            self.buttons();
            invalidate(self.hwnd);
        }
    }
    fn buttons(&self) {
        let v = &self.view;
        let allowed = self.can_act();
        let can_expand =
            v.tab == Tab::Processes && self.prefs.mode != Mode::Flat && self.query.is_empty();
        // SAFETY: the menu and controls belong to this window. IDs are installed once.
        unsafe {
            let bar = GetMenu(self.hwnd);
            for (id, checked) in [
                (GROUP, self.prefs.mode == Mode::Grouped),
                (TREE, self.prefs.mode == Mode::Tree),
                (FLAT, self.prefs.mode == Mode::Flat),
                (TIMELINE, v.timeline_open()),
            ] {
                CheckMenuItem(bar, id, if checked { MF_CHECKED } else { MF_UNCHECKED });
            }
            for n in 0..4 {
                CheckMenuItem(
                    bar,
                    SPEED + n,
                    if self.prefs.speed == n as usize {
                        MF_CHECKED
                    } else {
                        MF_UNCHECKED
                    },
                );
            }
            for (id, enabled) in [
                (SAVE, !v.busy && v.history.current().is_some()),
                (OPEN, !v.busy),
                (EXPAND_ALL, can_expand),
                (COLLAPSE_ALL, can_expand),
                (COLUMNS, v.tab != Tab::Performance),
                (RESET, !v.history.reviewing()),
                (TIMELINE, v.tab.historical() && !v.history.reviewing()),
                (REVIEW, v.tab.historical()),
                (PREV, v.tab.historical() && v.history.index() > 0),
                (
                    NEXT,
                    v.tab.historical() && v.history.index() + 1 < v.history.frames().len(),
                ),
                (LIVE, v.history.reviewing()),
            ] {
                EnableMenuItem(bar, id, if enabled { MF_ENABLED } else { MF_GRAYED });
            }
            if v.tab == Tab::Processes {
                let group = matches!(v.page().selected, Some(Key::Group(_)));
                let label = match v.page().selected.as_ref() {
                    Some(Key::Group(key)) if self.browser.groups.contains(key) => "Collapse",
                    Some(Key::Group(_)) => "Expand",
                    _ => "End task",
                };
                set_text(self.controls.action, label);
                EnableWindow(
                    self.controls.action,
                    if group {
                        v.page().query.is_empty() as i32
                    } else {
                        allowed as i32
                    },
                );
            } else {
                EnableWindow(self.controls.action, allowed as i32);
            }
            EnableWindow(self.controls.timeline, (!v.history.reviewing()) as i32);
        }
    }
    fn populate(&mut self) {
        let v = &mut self.view;
        let external = v.history.file().is_some();
        let commands = v.tab == Tab::Processes
            && !v.history.reviewing()
            && (self.query.commands() || self.browser.palette.commands());
        if self.commands != commands {
            let _ = self.requests.send(Request::Commands(commands));
            self.commands = commands;
        }
        v.report = match v.tab {
            Tab::Processes => {
                let report =
                    self.browser
                        .build(&v.history, &self.query, self.prefs.mode, v.order(), |a| {
                            let (path, id) = (a.path.as_deref(), a.app_id.as_deref());
                            if external {
                                self.icons.recorded_index(path, id)
                            } else {
                                self.icons.index(path, id)
                            }
                        });
                // SAFETY: one replacement timer per live list; historical time is driven by the cursor.
                unsafe {
                    KillTimer(self.hwnd, EXPIRY_TIMER);
                    if let Some(ms) = self.browser.expires {
                        SetTimer(self.hwnd, EXPIRY_TIMER, ms as u32, None);
                    }
                }
                report
            }
            Tab::Apps => {
                let historical;
                let book = if v.history.reviewing() {
                    historical = apps::Ledger::through(&v.history);
                    &historical
                } else {
                    &self.ledger
                };
                if !v.busy {
                    v.status = book.since();
                }
                let mut report = book.report(&self.query);
                for row in &mut report.rows {
                    if let Key::App(path) = &row.key {
                        let id = book.app_id(path);
                        row.icon = if external {
                            self.icons.recorded_index(Some(path), id)
                        } else {
                            self.icons.index(Some(path), id)
                        };
                    }
                }
                report
            }
            Tab::Startup => {
                let mut report = startup::report(&self.inventory.startup, &self.query);
                for row in &mut report.rows {
                    if let Key::Startup(id) = &row.key
                        && let Some(entry) = self.inventory.startup.iter().find(|e| e.id == *id)
                    {
                        row.icon = self.icons.index(entry.icon_path().as_deref(), None);
                    }
                }
                report
            }
            Tab::Services => services::report(&self.inventory.services, &self.query),
            Tab::Performance => Report::default(),
        };
    }
    fn update(&mut self, top: bool) {
        if self.view.tab != Tab::Performance {
            if self.view.tab != Tab::Processes {
                let order = self.view.order();
                self.view.report.arrange(order);
            }
            self.list.update(&self.view, top);
        }
        self.buttons();
        if !self.minimized {
            invalidate(self.hwnd);
        }
    }
    fn refresh(&mut self, top: bool) {
        self.populate();
        self.update(top);
    }
    fn rebuild(&mut self) {
        self.prefs.restore_sort(&mut self.view);
        self.populate();
        if self.view.tab != Tab::Performance {
            let (widths, order) = self.prefs.restore(&mut self.view);
            self.list.columns(&self.view, self.scale, &widths, &order);
        }
        self.controls.layout(&self.view, self.scale);
        self.update(true);
    }
    fn pointer(&mut self, x: i32, y: i32, pressed: bool) {
        let (x, y) = (self.scale.units(x), self.scale.units(y));
        if pressed && self.view.timeline_open() && self.view.graph().inset(0, -3).contains(x, y) {
            self.drag = true;
            // SAFETY: the window releases capture on button-up.
            unsafe {
                SetCapture(self.hwnd);
            }
        }
        if self.drag {
            self.view.seek(x);
            self.controls.layout(&self.view, self.scale);
            self.refresh(false);
        } else if pressed && self.view.tab == Tab::Performance {
            self.performance.click(&self.view, x, y);
            invalidate(self.hwnd);
        }
    }
    fn wheel(&mut self, delta: i32) {
        if self.view.tab == Tab::Performance {
            self.performance.wheel(&self.view, delta);
            invalidate(self.hwnd);
        }
    }
    fn refresh_inventory(&mut self, force: bool) {
        let tab = self.view.tab;
        self.inventory.refresh(&self.sender, tab, force);
        if !tab.historical() {
            self.view.error.clone_from(&self.inventory.error);
        }
    }

    fn sampled(&mut self, frame: Arc<Snapshot>) -> bool {
        self.browser.sampled = std::time::Instant::now();
        let v = &mut self.view;
        let live = !v.history.reviewing();
        let refresh = live && v.tab.historical() && !self.minimized;
        if !refresh || v.tab != Tab::Processes || !self.query.is_empty() {
            for activity in frame.telemetry.activity.values() {
                self.icons
                    .index(activity.path.as_deref(), activity.app_id.as_deref());
            }
        }
        let icons_changed = self.icons.poll();
        self.ledger.push(&frame);
        if v.tab.historical() {
            v.error = None;
        }
        v.history.push(frame);
        let icon_view = v.tab == Tab::Startup
            || (v.history.file().is_none() && matches!(v.tab, Tab::Processes | Tab::Apps));
        if !v.tab.historical() && !self.minimized {
            self.refresh_inventory(false);
        }
        refresh || (icons_changed && icon_view)
    }

    fn inventory_ready(&mut self, tab: Tab) -> bool {
        self.inventory.received(tab);
        if self.view.tab == tab {
            self.view.error = self.inventory.error.clone();
            true
        } else {
            self.refresh_inventory(false);
            false
        }
    }

    fn receive(&mut self) {
        let mut refresh = false;
        let mut rebuild = false;
        let mut changed = false;
        while let Ok(event) = self.events.try_recv() {
            changed |= !matches!(event, Event::Sample(Ok(_))) || self.view.error.is_some();
            match event {
                Event::Sample(Ok(frame)) => refresh |= self.sampled(frame),
                Event::Sample(Err(e)) => {
                    self.view.error = Some(format!("Sampling failed: {e} — retrying"))
                }
                Event::Startup(result) => {
                    self.inventory.error = Inventory::finish(result, &mut self.inventory.startup);
                    refresh |= self.inventory_ready(Tab::Startup);
                }
                Event::Services(result) => {
                    self.inventory.error = Inventory::finish(result, &mut self.inventory.services);
                    refresh |= self.inventory_ready(Tab::Services);
                }
                Event::Changed(result) => {
                    self.inventory.running = false;
                    self.view.status = match result {
                        Ok(()) => "Change applied".into(),
                        Err(e) => format!("Operation failed: {e}"),
                    };
                    self.refresh_inventory(true);
                    let _ = self.requests.send(Request::Refresh);
                }
                Event::Saved(result, name) => {
                    self.view.busy = false;
                    self.view.status = match result {
                        Ok(()) => format!("Saved {name}"),
                        Err(e) => format!("Save failed: {e}"),
                    };
                }
                Event::Loaded(result, name) => {
                    self.view.busy = false;
                    match result {
                        Ok(data) => {
                            self.icons.set_recording(Some(data.icons));
                            self.browser.collapsed.clear();
                            self.view.history.open(data.frames, name);
                            self.view.pages[Tab::Processes as usize].selected = None;
                            self.view.status.clear();
                            rebuild = true;
                        }
                        Err(e) => self.view.status = format!("Open failed: {e}"),
                    }
                }
            }
        }
        if rebuild && !self.view.tab.historical() {
            self.tab(Tab::Processes);
        } else if rebuild {
            self.rebuild();
        } else if refresh && !self.minimized {
            self.refresh(false);
        } else if changed && !self.minimized {
            self.buttons();
            invalidate(self.hwnd);
        }
    }
}

fn command(hwnd: HWND, id: u32) {
    if id == QUIT {
        // SAFETY: the user requested close on this window.
        unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
        return;
    }
    if matches!(id, OPEN | SAVE) {
        files::choose(hwnd, id == SAVE);
        return;
    }
    if id == FILTER_HELP {
        let tip = wide(
            "Search by name, PID or field. Spaces combine conditions; a minus sign excludes a match.\n\nname:editor cpu:>1 memory:>=100MiB\npublisher:\"Example Ltd\" -user:Guest\nstatus:running   pid:1234   path:\"Program Files\"\n\nProcess fields: name, pid, parent, path, publisher, user, command, cpu, gpu, vram (dedicated GPU memory), shared (shared GPU memory), memory, network, read, write, threads and handles.\n\nCommand lines are queried on demand, only in the live process list. Recordings exclude command lines.",
        );
        // SAFETY: the dialog borrows its caption and message only for this call.
        unsafe {
            MessageBoxW(hwnd, tip.as_ptr(), w!("Search Taskline"), MB_OK);
        }
        return;
    }
    if id == HIGHLIGHT {
        let Some(settings) = with_window(|w| w.prefs.highlighting.clone()) else {
            return;
        };
        if let Some(mut edited) = highlight_panel::edit(hwnd, &settings) {
            edited.normalize();
            with_window(|w| {
                w.browser.palette = highlight::Palette::compile(&edited);
                w.prefs.highlighting = edited;
                if let Err(e) = w.prefs.save() {
                    w.view.status = format!("Could not save colours: {e}");
                }
                w.refresh(false);
            });
        }
        return;
    }
    if id == COLUMNS {
        context(hwnd, null_mut(), -1, -1);
        return;
    }
    if id == RESET {
        with_window(|w| w.tab(Tab::Apps));
        management::apply(hwnd, 0);
        return;
    }
    if id == ACTION || id == DEFAULT_ACTION || id == TOGGLE_BRANCH {
        if with_window(|w| {
            if id == ACTION && !matches!(w.view.page().selected, Some(Key::Group(_))) {
                return false;
            }
            w.set_branch(None)
        }) == Some(true)
            || id == TOGGLE_BRANCH
        {
            return;
        }
        let tab = with_window(|w| w.view.tab);
        if id == DEFAULT_ACTION && tab == Some(Tab::Processes) {
            return;
        }
        if matches!(tab, Some(Tab::Services | Tab::Startup)) {
            let list = with_window(|w| w.controls.list).unwrap_or(null_mut());
            context(hwnd, list, -1, -1);
        } else if id == ACTION {
            management::apply(hwnd, 0);
        }
        return;
    }
    if (ACT..ACT + 64).contains(&id) {
        management::apply(hwnd, (id - ACT) as usize);
        return;
    }
    with_window(|w| {
        match id {
            SEARCH => {
                if w.view.tab == Tab::Performance {
                    w.tab(Tab::Processes);
                }
                // SAFETY: edit is a visible, same-thread control.
                unsafe {
                    SetFocus(w.controls.edit);
                    SendMessageW(w.controls.edit, EM_SETSEL, 0, -1);
                }
            }
            GROUP | TREE | FLAT => {
                w.prefs.mode = match id {
                    GROUP => Mode::Grouped,
                    TREE => Mode::Tree,
                    _ => Mode::Flat,
                };
                if w.view.tab != Tab::Processes {
                    w.tab(Tab::Processes);
                } else {
                    if matches!(w.view.page().selected, Some(Key::Group(_))) {
                        w.view.page_mut().selected = None;
                    }
                    w.refresh(true);
                }
            }
            EXPAND_ALL | COLLAPSE_ALL if w.view.tab == Tab::Processes && w.query.is_empty() => {
                w.browser.groups.clear();
                w.browser.collapsed.clear();
                if id == EXPAND_ALL && w.prefs.mode == Mode::Grouped {
                    for row in &w.view.report.rows {
                        if let Key::Group(key) = &row.key {
                            w.browser.groups.insert(key.clone());
                        }
                    }
                } else if id == COLLAPSE_ALL && w.prefs.mode == Mode::Tree {
                    w.refresh(false);
                    for row in &w.view.report.rows {
                        if row.branch
                            && let Key::Process(key) = row.key
                        {
                            w.browser.collapsed.insert(key);
                        }
                    }
                }
                w.refresh(true);
            }
            REFRESH => {
                let _ = w.requests.send(Request::Refresh);
                w.refresh_inventory(true);
            }
            TIMELINE if !w.view.history.reviewing() => {
                w.view.timeline = !w.view.timeline;
                w.prefs.timeline = w.view.timeline;
                w.controls.layout(&w.view, w.scale);
            }
            REVIEW | LIVE | PREV | NEXT | FIRST if w.view.tab.historical() || id == LIVE => {
                match id {
                    LIVE => w.go_live(),
                    REVIEW if w.view.history.reviewing() => w.go_live(),
                    PREV => w.view.history.move_by(-1),
                    NEXT => w.view.history.move_by(1),
                    FIRST => w.view.history.seek(0),
                    _ => w.view.history.move_by(0),
                }
                w.controls.layout(&w.view, w.scale);
                w.refresh(false);
            }
            n if (COL..=COL + 99).contains(&n) => {
                w.prefs
                    .toggle(w.controls.list, &w.view, w.scale, (n - COL) as usize);
                w.rebuild();
            }
            n if (SPEED..SPEED + 4).contains(&n) => {
                w.prefs.speed = (n - SPEED) as usize;
                let _ = w.requests.send(Request::Speed(w.prefs.speed));
            }
            _ => {}
        }
        w.buttons();
        invalidate(hwnd);
    });
}

fn main() {
    if let Err(e) = desktop::run() {
        let text: Vec<_> = format!("Could not start Taskline: {e}\0")
            .encode_utf16()
            .collect();
        // SAFETY: message and title are terminated and remain live until the call returns.
        unsafe {
            MessageBoxW(
                null_mut(),
                text.as_ptr(),
                w!("Taskline"),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}
