use crate::{
    Event, Sender, Window, invalidate,
    model::ProcessId,
    process::{self, Action},
    report::Key,
    services,
    shell::*,
    startup,
    view::Tab,
    with_window,
};
use std::{
    io, thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::*, UI::WindowsAndMessaging::*};

#[derive(Default)]
pub struct Inventory {
    pub services: Vec<services::Entry>,
    pub startup: Vec<startup::Entry>,
    fetching: bool,
    pending: Option<(Tab, Sender)>,
    pub running: bool,
    refreshed: Option<(Tab, Instant)>,
    pub error: Option<String>,
}
impl Inventory {
    pub fn refresh(&mut self, sender: &Sender, tab: Tab, force: bool) {
        if tab.historical() {
            self.pending = None;
            return;
        }
        if self.running {
            return;
        }
        if force {
            self.error = None;
            self.refreshed = None;
        }
        if self.fetching {
            if force {
                self.pending = Some((tab, sender.clone()));
            }
            return;
        }
        if self
            .refreshed
            .is_some_and(|(last, t)| last == tab && t.elapsed() < Duration::from_secs(4))
        {
            return;
        }
        let sender = sender.clone();
        match thread::Builder::new().spawn(move || {
            sender.send(if tab == Tab::Services {
                Event::Services(services::list())
            } else {
                Event::Startup(startup::list())
            });
        }) {
            Ok(_) => self.fetching = true,
            Err(e) => {
                self.error = Some(format!("Refresh failed: {e}"));
                self.refreshed = Some((tab, Instant::now()));
            }
        }
    }
    pub fn finish<T>(result: io::Result<Vec<T>>, entries: &mut Vec<T>) -> Option<String> {
        match result {
            Ok(items) => {
                *entries = items;
                None
            }
            Err(e) => Some(format!("Refresh failed: {e}")),
        }
    }
    pub fn received(&mut self, tab: Tab) {
        self.fetching = false;
        self.refreshed = Some((tab, Instant::now()));
        if let Some((tab, sender)) = self.pending.take() {
            self.refresh(&sender, tab, true);
        }
    }
}

const PROCESS_ACTIONS: [(&str, Action); 6] = [
    ("End task", Action::End),
    ("Set priority: below normal", Action::BelowNormal),
    ("Set priority: normal", Action::Normal),
    ("Set priority: above normal", Action::AboveNormal),
    ("Toggle efficiency mode", Action::Efficiency),
    ("Open file location", Action::Location),
];

#[derive(PartialEq)]
enum Target<'a> {
    Process(ProcessId),
    Startup(&'a startup::Entry),
    Service(&'a services::Entry),
    Reset,
}

fn enabled(id: ProcessId) -> bool {
    id.created != 0 && id.pid > 4 && id.pid != std::process::id()
}

impl Target<'_> {
    fn actions(&self) -> Vec<(&'static str, bool)> {
        match self {
            Self::Process(id) => {
                let enabled = enabled(*id);
                PROCESS_ACTIONS.map(|(label, _)| (label, enabled)).into()
            }
            Self::Startup(entry) => entry.actions(),
            Self::Service(entry) => entry.actions(),
            Self::Reset => vec![("Reset app history", true)],
        }
    }
}

enum Operation {
    Process(ProcessId, Action),
    Startup(startup::Entry, usize),
    Service(services::Entry, usize),
    Reset,
}
impl Operation {
    fn target(&self) -> Target<'_> {
        match self {
            Self::Process(id, _) => Target::Process(*id),
            Self::Startup(entry, _) => Target::Startup(entry),
            Self::Service(entry, _) => Target::Service(entry),
            Self::Reset => Target::Reset,
        }
    }

    fn run(self) -> io::Result<()> {
        match self {
            Self::Process(id, action) => process::apply(id, action),
            Self::Startup(entry, i) => entry.apply(i),
            Self::Service(entry, i) => entry.apply(i),
            Self::Reset => unreachable!(),
        }
    }
}
impl Window {
    fn target(&self) -> Option<Target<'_>> {
        let v = &self.view;
        if self.inventory.running || (v.tab.historical() && v.history.reviewing()) {
            return None;
        }
        if v.tab == Tab::Apps {
            return Some(Target::Reset);
        }
        if !v.tab.historical()
            && (self.inventory.error.is_some()
                || self.inventory.refreshed.is_none_or(|(tab, _)| tab != v.tab))
        {
            return None;
        }
        let key = v.page().selected.as_ref()?;
        if !v.report.rows.iter().any(|r| r.key == *key && !r.exited) {
            return None;
        }
        match key {
            Key::Process(id) => Some(Target::Process(*id)),
            Key::Service(id) => self
                .inventory
                .services
                .iter()
                .find(|e| e.id == *id)
                .map(Target::Service),
            Key::Startup(id) => self
                .inventory
                .startup
                .iter()
                .find(|e| e.id == *id)
                .map(Target::Startup),
            _ => None,
        }
    }

    pub fn can_act(&self) -> bool {
        match self.target() {
            None => false,
            Some(Target::Process(id)) => enabled(id),
            Some(Target::Reset) => true,
            Some(target) => target.actions().iter().any(|(_, allowed)| *allowed),
        }
    }

    pub fn set_branch(&mut self, open: Option<bool>) -> bool {
        let Some(selected) = self.view.page().selected.as_ref() else {
            return false;
        };
        let Some(row) = self
            .view
            .report
            .rows
            .iter()
            .find(|r| r.key == *selected && r.branch)
        else {
            return false;
        };
        if !self.view.page().query.trim().is_empty() {
            return true;
        }
        let open = open.unwrap_or(!row.expanded);
        match selected {
            Key::Group(name) => {
                if open {
                    self.browser.groups.insert(name.clone());
                } else {
                    self.browser.groups.remove(name);
                }
            }
            Key::Process(id) => {
                if open {
                    self.browser.collapsed.remove(id);
                } else {
                    self.browser.collapsed.insert(*id);
                }
            }
            _ => return false,
        }
        self.refresh(false);
        true
    }
    fn operation(&self, index: usize) -> Option<(String, Operation)> {
        let target = self.target()?;
        let (title, true) = *target.actions().get(index)? else {
            return None;
        };
        Some(match target {
            Target::Reset => (
                "Reset the app history collected since launch?".to_owned(),
                Operation::Reset,
            ),
            Target::Process(id) => {
                let process = self.view.history.current()?.get(id)?;
                let action = PROCESS_ACTIONS[index].1;
                let suffix = if matches!(action, Action::End) {
                    "\n\nUnsaved work may be lost."
                } else {
                    ""
                };
                (
                    format!("{title}: {} (PID {})?{suffix}", process.name, id.pid),
                    Operation::Process(id, action),
                )
            }
            Target::Service(entry) => (
                format!("{title}: {:?} ({:?})?", entry.name, entry.id),
                Operation::Service(entry.clone(), index),
            ),
            Target::Startup(entry) => (
                format!("{title}: {entry}?"),
                Operation::Startup(entry.clone(), index),
            ),
        })
    }
}

pub fn apply(hwnd: HWND, index: usize) {
    let Some((question, action)) = with_window(|w| w.operation(index)).flatten() else {
        return;
    };
    if !matches!(action, Operation::Process(_, Action::Location)) {
        let question = wide(&question);
        // SAFETY: both strings live until the modal call returns; no state borrow is held.
        let response = unsafe {
            MessageBoxW(
                hwnd,
                question.as_ptr(),
                windows_sys::core::w!("Taskline"),
                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        };
        if response == 0 {
            let error = io::Error::last_os_error();
            with_window(|w| w.view.status = format!("Could not confirm action: {error}"));
            invalidate(hwnd);
        }
        if response != IDYES {
            return;
        }
    }
    with_window(|w| {
        if w.target() != Some(action.target()) {
            w.view.status = "Selection changed; try again".into();
            return;
        }
        if matches!(action, Operation::Reset) {
            w.ledger = Default::default();
            w.view.status.clear();
            w.refresh(true);
            return;
        }
        let sender = w.sender.clone();
        match thread::Builder::new().spawn(move || {
            sender.send(Event::Changed(action.run()));
        }) {
            Ok(worker) => {
                w.operation = Some(worker);
                w.inventory.running = true;
                w.view.status = "Applying change...".into();
                w.buttons();
            }
            Err(e) => w.view.status = format!("Operation failed: {e}"),
        }
    });
    invalidate(hwnd);
}

pub fn context(hwnd: HWND, source: HWND, mut x: i32, mut y: i32) {
    let Some((menu, tab, selection)) = with_window(|w| {
        if w.view.tab == Tab::Performance {
            return None;
        }
        // SAFETY: the list and its header belong to this UI; bounds are caller-allocated.
        unsafe {
            let keyboard = x == -1 && y == -1;
            if keyboard {
                let mut cursor = POINT::default();
                GetCursorPos(&mut cursor);
                x = cursor.x;
                y = cursor.y;
            }
            let header = w.list.header();
            let mut bounds = RECT::default();
            if source == header
                || source.is_null()
                || (!keyboard
                    && GetWindowRect(header, &mut bounds) != 0
                    && x >= bounds.left
                    && x < bounds.right
                    && y >= bounds.top
                    && y < bounds.bottom)
            {
                w.prefs.capture(w.controls.list, &w.view, w.scale);
                return Some((w.prefs.menu(&w.view), w.view.tab, None));
            }
        }
        let menu = Menu::popup();
        if let Some(row) = w
            .view
            .report
            .rows
            .iter()
            .find(|r| r.branch && Some(&r.key) == w.view.page().selected.as_ref())
        {
            menu.add(
                TOGGLE_BRANCH,
                if row.expanded { "Collapse" } else { "Expand" },
                false,
                w.query.is_empty(),
            );
        }
        if let Some(target) = w.target() {
            for (i, (label, enabled)) in target.actions().into_iter().enumerate() {
                menu.add(ACT + i as u32, label, false, enabled);
            }
        }
        if w.view.tab == Tab::Processes {
            use crate::process_table::Mode;
            menu.separator();
            for (cmd, label, mode) in [
                (GROUP, "Grouped", Mode::Grouped),
                (TREE, "Tree", Mode::Tree),
                (FLAT, "Flat", Mode::Flat),
            ] {
                menu.add(cmd, label, w.prefs.mode == mode, true);
            }
            menu.item(HIGHLIGHT, "Highlighting...");
        }
        menu.item(COLUMNS, "Select columns...");
        menu.item(REFRESH, "Refresh\tF5");
        Some((menu, w.view.tab, w.view.page().selected.clone()))
    })
    .flatten() else {
        return;
    };
    let cmd = menu.show(hwnd, x, y);
    if cmd == 0 {
        return;
    }
    let targeted = cmd == TOGGLE_BRANCH || (ACT..ACT + 64).contains(&cmd);
    if with_window(|w| w.view.tab == tab && (!targeted || w.view.page().selected == selection))
        == Some(true)
    {
        crate::command(hwnd, cmd);
    }
}
