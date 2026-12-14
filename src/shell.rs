use crate::{
    draw::{Face, Fonts, Scale, rect},
    view::{Tab, View},
};
use std::{
    io,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        UI::{Controls::*, WindowsAndMessaging::*},
    },
    core::w,
};

pub const OPEN: u32 = 100;
pub const SAVE: u32 = 101;
pub const QUIT: u32 = 102;
pub const SEARCH: u32 = 103;
pub const REVIEW: u32 = 104;
pub const TIMELINE: u32 = 105;
pub const PREV: u32 = 106;
pub const NEXT: u32 = 107;
pub const LIVE: u32 = 108;
pub const REFRESH: u32 = 109;
pub const COLUMNS: u32 = 110;
pub const ACTION: u32 = 111;
pub const GROUP: u32 = 112;
pub const RESET: u32 = 113;
pub const TREE: u32 = 114;
pub const FLAT: u32 = 115;
pub const HIGHLIGHT: u32 = 116;
pub const EXPAND_ALL: u32 = 117;
pub const COLLAPSE_ALL: u32 = 118;
pub const TOGGLE_BRANCH: u32 = 119;
pub const SPEED: u32 = 120;
pub const FILTER_HELP: u32 = 130;
pub const COL: u32 = 200;
pub const ACT: u32 = 400;

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}
pub fn set_text(handle: HWND, text: &str) {
    // SAFETY: the target copies this terminated buffer synchronously.
    unsafe {
        SetWindowTextW(handle, wide(text).as_ptr());
    }
}

pub struct Menu(HMENU);
impl Menu {
    pub fn popup() -> Self {
        // SAFETY: the returned menu is uniquely owned until transferred or dropped.
        Self(unsafe { CreatePopupMenu() })
    }
    pub fn add(&self, id: u32, title: &str, checked: bool, enabled: bool) {
        let flags = if checked { MF_CHECKED } else { 0 } | if enabled { 0 } else { MF_GRAYED };
        // SAFETY: AppendMenuW copies the title, and IDs are numeric, not pointers.
        unsafe {
            AppendMenuW(self.0, flags, id as usize, wide(title).as_ptr());
        }
    }
    pub fn item(&self, id: u32, title: &str) {
        self.add(id, title, false, true);
    }
    pub fn separator(&self) {
        // SAFETY: a separator has no command or string.
        unsafe {
            AppendMenuW(self.0, MF_SEPARATOR, 0, null());
        }
    }
    fn attach(&self, title: &str, child: Menu) -> io::Result<()> {
        // SAFETY: on success the parent owns the child menu.
        if unsafe { AppendMenuW(self.0, MF_POPUP, child.0 as usize, wide(title).as_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(child);
        Ok(())
    }
    pub fn show(&self, owner: HWND, x: i32, y: i32) -> u32 {
        // SAFETY: owner is a live window and the menu is retained throughout the nested loop.
        unsafe {
            TrackPopupMenu(
                self.0,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                x,
                y,
                0,
                owner,
                null(),
            ) as u32
        }
    }
    pub fn install(hwnd: HWND) -> io::Result<()> {
        // SAFETY: the window assumes ownership of the complete menu on successful SetMenu.
        unsafe {
            let bar = Self(CreateMenu());
            if bar.0.is_null() {
                return Err(io::Error::last_os_error());
            }
            let file = Self::popup();
            file.item(OPEN, "&Open recording...\tCtrl+O");
            file.item(SAVE, "&Save recording as...\tCtrl+S");
            file.separator();
            file.item(QUIT, "E&xit\tAlt+F4");
            bar.attach("&File", file)?;
            let view = Self::popup();
            view.item(REFRESH, "&Refresh now\tF5");
            view.item(SEARCH, "&Find...\tCtrl+F");
            view.item(COLUMNS, "Select &columns...");
            let modes = Self::popup();
            modes.item(GROUP, "&Grouped\tCtrl+1");
            modes.item(TREE, "&Tree\tCtrl+2");
            modes.item(FLAT, "&Flat\tCtrl+3");
            modes.separator();
            modes.item(EXPAND_ALL, "Expand all");
            modes.item(COLLAPSE_ALL, "Collapse all");
            view.attach("Process &view", modes)?;
            view.item(HIGHLIGHT, "&Highlighting...");
            view.separator();
            let speed = Self::popup();
            for (i, name) in ["Adaptive", "High (0.5 s)", "Normal (1 s)", "Low (4 s)"]
                .iter()
                .enumerate()
            {
                speed.item(SPEED + i as u32, name);
            }
            view.attach("Update &speed", speed)?;
            view.item(RESET, "Reset app history...");
            bar.attach("&View", view)?;
            let history = Self::popup();
            history.item(TIMELINE, "Show &timeline\tCtrl+T");
            history.item(REVIEW, "&Pause or resume\tSpace");
            history.item(PREV, "Previous sample\tLeft");
            history.item(NEXT, "Next sample\tRight");
            history.item(LIVE, "Go &live\tEnd");
            bar.attach("&History", history)?;
            let help = Self::popup();
            help.item(FILTER_HELP, "Search &syntax");
            bar.attach("&Help", help)?;
            if SetMenu(hwnd, bar.0) == 0 {
                return Err(io::Error::last_os_error());
            }
            std::mem::forget(bar);
        }
        Ok(())
    }
}
impl Drop for Menu {
    fn drop(&mut self) {
        // SAFETY: only unattached menus retain an owning wrapper.
        unsafe {
            DestroyMenu(self.0);
        }
    }
}

pub struct Controls {
    pub tabs: HWND,
    pub edit: HWND,
    pub list: HWND,
    pub pause: HWND,
    pub action: HWND,
    pub timeline: HWND,
}
impl Controls {
    pub fn create(parent: HWND, instance: HINSTANCE) -> io::Result<Self> {
        // SAFETY: common controls are created on the parent's thread, with static class names.
        unsafe {
            let init = INITCOMMONCONTROLSEX {
                dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
                dwICC: ICC_LISTVIEW_CLASSES | ICC_TAB_CLASSES | ICC_STANDARD_CLASSES,
            };
            if InitCommonControlsEx(&init) == 0 {
                return Err(io::Error::last_os_error());
            }
            let child = |class, title, style, id: u32, ex| {
                let handle = CreateWindowExW(
                    ex,
                    class,
                    title,
                    style | WS_CHILD | WS_VISIBLE | WS_TABSTOP,
                    0,
                    0,
                    1,
                    1,
                    parent,
                    id as usize as HMENU,
                    instance,
                    null(),
                );
                if handle.is_null() {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(handle)
                }
            };
            let tabs = child(WC_TABCONTROLW, null(), TCS_SINGLELINE, 10, 0)?;
            let list = child(
                WC_LISTVIEWW,
                null(),
                LVS_REPORT
                    | LVS_SINGLESEL
                    | LVS_SHOWSELALWAYS
                    | LVS_OWNERDATA
                    | LVS_SHAREIMAGELISTS,
                11,
                WS_EX_CLIENTEDGE,
            )?;
            let edit = child(
                w!("EDIT"),
                null(),
                ES_AUTOHSCROLL as u32,
                12,
                WS_EX_CLIENTEDGE,
            )?;
            let pause = child(w!("BUTTON"), w!("Pause"), 0, REVIEW, 0)?;
            let action = child(w!("BUTTON"), null(), 0, ACTION, 0)?;
            let timeline = child(
                w!("BUTTON"),
                w!("History"),
                BS_AUTOCHECKBOX as u32,
                TIMELINE,
                0,
            )?;
            SendMessageW(edit, EM_SETLIMITTEXT, 512, 0);
            SendMessageW(edit, EM_SETCUEBANNER, 0, w!("Search  (Ctrl+F)") as isize);
            SendMessageW(
                list,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                0,
                (LVS_EX_FULLROWSELECT
                    | LVS_EX_DOUBLEBUFFER
                    | LVS_EX_HEADERDRAGDROP
                    | LVS_EX_INFOTIP
                    | LVS_EX_LABELTIP) as isize,
            );
            SetWindowTheme(list, w!("Explorer"), null());
            for (i, tab) in Tab::ALL.into_iter().enumerate() {
                let mut name = wide(tab.text());
                let item = TCITEMW {
                    mask: TCIF_TEXT,
                    pszText: name.as_mut_ptr(),
                    ..Default::default()
                };
                if SendMessageW(tabs, TCM_INSERTITEMW, i, (&raw const item) as isize) == -1 {
                    return Err(io::Error::other("Could not add a tab"));
                }
            }
            Ok(Self {
                tabs,
                list,
                edit,
                pause,
                action,
                timeline,
            })
        }
    }
    pub fn font(&self, fonts: &Fonts) {
        // SAFETY: these child controls release the borrowed font before it is dropped.
        unsafe {
            for h in [
                self.tabs,
                self.edit,
                self.list,
                self.pause,
                self.timeline,
                self.action,
            ] {
                SendMessageW(h, WM_SETFONT, fonts.get(Face::Small) as usize, 1);
            }
        }
    }
    pub fn layout(&self, v: &View, scale: Scale) {
        // SAFETY: all controls are owned by this window and positioned in client coordinates.
        unsafe {
            let performance = v.tab == Tab::Performance;
            let historical = v.tab.historical();
            for (h, r, show) in [
                (self.tabs, rect(7, 11, v.w - 315, 29), true),
                (self.edit, rect(v.w - 291, 9, 282, 24), !performance),
                (self.list, v.list(), !performance),
                (self.timeline, rect(v.w - 288, v.h - 24, 79, 21), historical),
                (self.pause, rect(v.w - 207, v.h - 25, 85, 23), historical),
                (
                    self.action,
                    rect(v.w - 116, v.h - 25, 108, 23),
                    !performance,
                ),
            ] {
                SetWindowPos(
                    h,
                    null_mut(),
                    scale.px(r.x),
                    scale.px(r.y),
                    scale.px(r.w),
                    scale.px(r.h),
                    SWP_NOZORDER
                        | SWP_NOACTIVATE
                        | if show { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW },
                );
            }
            SendMessageW(self.tabs, TCM_SETCURSEL, v.tab as usize, 0);
            SendMessageW(self.timeline, BM_SETCHECK, v.timeline_open() as usize, 0);
            SetWindowTextW(
                self.pause,
                if v.history.reviewing() {
                    w!("Go live")
                } else {
                    w!("Pause")
                },
            );
            SetWindowTextW(
                self.action,
                match v.tab {
                    Tab::Processes => w!("End task"),
                    Tab::Apps => w!("Reset history"),
                    Tab::Startup => w!("Change status"),
                    Tab::Services => w!("Service actions"),
                    Tab::Performance => w!(""),
                },
            );
        }
    }
}
