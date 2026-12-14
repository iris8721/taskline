mod template;

use crate::{
    draw::bgr,
    highlight::{Highlighting, Kind, Rule},
    search::Query,
    shell::set_text,
};
use std::{cell::RefCell, ptr::null};
use template::Template;
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{Dialogs::*, *},
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

const RULES: i32 = 101;
const COLOR: i32 = 102;
const UP: i32 = 103;
const DOWN: i32 = 104;
const ADD: i32 = 105;
const EDIT: i32 = 106;
const REMOVE: i32 = 107;
const DURATION: i32 = 108;
const DEFAULTS: i32 = 109;
const QUERY: i32 = 110;
const RESIZE_COLUMNS: u32 = WM_APP + 1;
const MAX_CUSTOM: usize = 128;
const SS_ETCHEDHORZ: u32 = 0x10;

struct Panel {
    draft: Highlighting,
    palette: [COLORREF; 16],
}

fn template() -> Template {
    let mut t = Template::new("Highlighting", 346, 292);
    t.label(
        [9, 8, 328, 10],
        "&Rules in priority order. The first enabled match wins.",
    );
    t.control(
        RULES,
        "SysListView32",
        "",
        [9, 21, 249, 198],
        WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS | LVS_NOCOLUMNHEADER,
    );
    for (id, y, text) in [
        (COLOR, 21, "Co&lour..."),
        (UP, 43, "Move &up"),
        (DOWN, 61, "Move &down"),
        (ADD, 83, "&Add rule..."),
        (EDIT, 101, "&Edit rule..."),
        (REMOVE, 119, "Re&move"),
    ] {
        t.button(id, 265, y, 72, text);
    }
    t.label(
        [9, 224, 328, 10],
        "Custom rules use search syntax. Example: name:chrome.exe cpu:>10%",
    );
    t.label([9, 244, 132, 10], "New and exited process &duration:");
    t.control(
        DURATION,
        "EDIT",
        "",
        [143, 241, 41, 14],
        WS_TABSTOP | ES_NUMBER as u32,
    );
    t.label([189, 244, 148, 10], "ms  (0–30000; 0 turns both off)");
    t.control(-1, "STATIC", "", [9, 262, 328, 1], SS_ETCHEDHORZ);
    t.button(DEFAULTS, 9, 270, 76, "Restore de&faults");
    t.ok_cancel(337, 270);
    t
}

pub fn edit(hwnd: HWND, current: &Highlighting) -> Option<Highlighting> {
    let t = template();
    let panel = RefCell::new(Panel {
        draft: current.clone(),
        palette: [0xffffff; 16],
    });
    // SAFETY: the modal call keeps both the template and the dialog's state alive.
    let result = unsafe {
        DialogBoxIndirectParamW(
            GetModuleHandleW(null()),
            t.ptr(),
            hwnd,
            Some(panel_proc),
            (&raw const panel) as isize,
        )
    };
    (result == IDOK as isize).then(|| panel.into_inner().draft)
}

fn text(hwnd: HWND, id: i32) -> String {
    // SAFETY: the edit is on this thread and the size includes space for the terminator.
    unsafe {
        let edit = GetDlgItem(hwnd, id);
        let mut buf = vec![0; GetWindowTextLengthW(edit) as usize + 1];
        let n = GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

fn query(owner: HWND, value: &mut String) -> bool {
    let mut t = Template::new(
        if value.is_empty() {
            "Add rule"
        } else {
            "Edit rule"
        },
        289,
        86,
    );
    t.label([9, 8, 271, 10], "Search &query:");
    t.control(
        QUERY,
        "EDIT",
        "",
        [9, 21, 271, 14],
        WS_TABSTOP | ES_AUTOHSCROLL as u32,
    );
    t.label([9, 40, 271, 20], "All terms must match. Quote values that contain spaces.\nExample: name:chrome.exe cpu:>10%");
    t.ok_cancel(280, 63);
    // SAFETY: query_proc borrows value for the modal call and writes only on acceptance.
    let result = unsafe {
        DialogBoxIndirectParamW(
            GetModuleHandleW(null()),
            t.ptr(),
            owner,
            Some(query_proc),
            std::ptr::from_mut(value) as isize,
        )
    };
    result == IDOK as isize
}

unsafe extern "system" fn query_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    // SAFETY: GWLP_USERDATA retains query's string pointer only for this modal call.
    unsafe {
        match msg {
            WM_INITDIALOG => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp);
                set_text(GetDlgItem(hwnd, QUERY), &*(lp as *const String));
            }
            WM_COMMAND if wp as i32 == IDOK => {
                let value = text(hwnd, QUERY);
                let value = value.trim();
                if !Query::valid_rule(value) {
                    MessageBoxW(
                        hwnd,
                        w!(
                            "Enter a valid search query of up to 512 characters.\nExample: name:chrome.exe cpu:>10%"
                        ),
                        w!("Search query"),
                        MB_ICONWARNING,
                    );
                    SendMessageW(hwnd, WM_NEXTDLGCTL, GetDlgItem(hwnd, QUERY) as usize, 1);
                } else {
                    let result = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut String;
                    value.clone_into(&mut *result);
                    EndDialog(hwnd, IDOK as isize);
                }
            }
            WM_COMMAND if wp as i32 == IDCANCEL => {
                EndDialog(hwnd, 0);
            }
            _ => return 0,
        }
    }
    1
}

fn columns(list: HWND) {
    // SAFETY: the report control owns two columns; reserve a swatch at the trailing edge.
    unsafe {
        let mut r = RECT::default();
        GetClientRect(list, &mut r);
        let swatch = r.right / 7;
        SendMessageW(list, LVM_SETCOLUMNWIDTH, 0, (r.right - swatch) as isize);
        SendMessageW(list, LVM_SETCOLUMNWIDTH, 1, swatch as isize);
    }
}

fn swatch(draw: &NMCUSTOMDRAW) -> isize {
    match draw.dwDrawStage {
        CDDS_PREPAINT => return CDRF_NOTIFYITEMDRAW as isize,
        CDDS_ITEMPREPAINT => return CDRF_NOTIFYPOSTPAINT as isize,
        CDDS_ITEMPOSTPAINT => {}
        _ => return 0,
    }
    // SAFETY: the list supplies this DC for the notification. Both brushes are borrowed.
    unsafe {
        let mut r = RECT {
            top: 1,
            left: LVIR_BOUNDS as i32,
            ..Default::default()
        };
        if SendMessageW(
            draw.hdr.hwndFrom,
            LVM_GETSUBITEMRECT,
            draw.dwItemSpec,
            (&raw mut r) as isize,
        ) != 0
        {
            let inset = (r.bottom - r.top) / 7;
            InflateRect(&mut r, -2 * inset, -inset);
            let old = SetDCBrushColor(draw.hdc, draw.lItemlParam as u32);
            FillRect(draw.hdc, &r, GetStockObject(DC_BRUSH));
            SetDCBrushColor(draw.hdc, old);
            FrameRect(draw.hdc, &r, GetSysColorBrush(COLOR_3DSHADOW));
        }
    }
    0
}

fn selected(list: HWND) -> Option<usize> {
    // SAFETY: this message returns an item index or -1.
    let i = unsafe { SendMessageW(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize) };
    usize::try_from(i).ok()
}

impl Panel {
    fn can_add(&self) -> bool {
        self.draft
            .rules
            .iter()
            .filter(|r| r.kind == Kind::Custom)
            .count()
            < MAX_CUSTOM
    }

    fn buttons(&self, hwnd: HWND, index: Option<usize>) {
        let rules = &self.draft.rules;
        let custom = index
            .and_then(|i| rules.get(i))
            .is_some_and(|r| r.kind == Kind::Custom);
        // SAFETY: each button belongs to this dialog.
        unsafe {
            for (id, enabled) in [
                (COLOR, index.is_some()),
                (UP, index.is_some_and(|i| i > 0)),
                (DOWN, index.is_some_and(|i| i + 1 < rules.len())),
                (ADD, self.can_add()),
                (EDIT, custom),
                (REMOVE, custom),
            ] {
                EnableWindow(GetDlgItem(hwnd, id), enabled as i32);
            }
        }
    }

    fn row(list: HWND, index: usize, rule: &Rule, insert: bool) {
        let prefix = if rule.kind == Kind::Custom {
            "Custom: "
        } else {
            ""
        };
        let mut label: Vec<_> = prefix
            .encode_utf16()
            .chain(rule.label().encode_utf16())
            .chain([0])
            .collect();
        let item = LVITEMW {
            mask: LVIF_TEXT | LVIF_PARAM,
            pszText: label.as_mut_ptr(),
            iItem: index as i32,
            lParam: bgr(rule.color) as isize,
            stateMask: LVIS_STATEIMAGEMASK,
            state: if rule.enabled { 2 << 12 } else { 1 << 12 },
            ..Default::default()
        };
        // SAFETY: the control copies the label. Insertion resets the checkbox, so set it last.
        unsafe {
            let msg = if insert {
                LVM_INSERTITEMW
            } else {
                LVM_SETITEMW
            };
            SendMessageW(list, msg, 0, (&raw const item) as isize);
            SendMessageW(list, LVM_SETITEMSTATE, index, (&raw const item) as isize);
        }
    }

    fn select(&self, hwnd: HWND, list: HWND, index: usize) {
        let item = LVITEMW {
            stateMask: LVIS_SELECTED | LVIS_FOCUSED,
            state: LVIS_SELECTED | LVIS_FOCUSED,
            ..Default::default()
        };
        // SAFETY: the single-selection control consumes this state synchronously.
        unsafe {
            SendMessageW(list, LVM_SETITEMSTATE, index, (&raw const item) as isize);
            SendMessageW(list, LVM_ENSUREVISIBLE, index, 0);
        }
        self.buttons(hwnd, selected(list));
    }

    fn populate(&self, hwnd: HWND, list: HWND) {
        // SAFETY: both controls are children of this dialog.
        unsafe {
            SetDlgItemInt(hwnd, DURATION, self.draft.duration_ms, 0);
            SendMessageW(list, WM_SETREDRAW, 0, 0);
            SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
            for (i, rule) in self.draft.rules.iter().enumerate() {
                Self::row(list, i, rule, true);
            }
            SendMessageW(list, WM_SETREDRAW, 1, 0);
            columns(list);
            self.select(hwnd, list, 0);
            InvalidateRect(list, null(), 1);
        }
    }

    fn command(&mut self, hwnd: HWND, list: HWND, id: i32) {
        if id == ADD && !self.can_add() {
            return;
        }
        let rules = &mut self.draft.rules;
        let mut i = selected(list).unwrap_or(rules.len());
        // SAFETY: modal child dialogs return before their stack storage expires.
        unsafe {
            match id {
                IDOK => {
                    let duration = text(hwnd, DURATION).parse::<u32>();
                    if let Ok(ms @ 0..=30000) = duration {
                        self.draft.duration_ms = ms;
                        EndDialog(hwnd, IDOK as isize);
                    } else {
                        MessageBoxW(
                            hwnd,
                            w!("Enter a duration from 0 to 30000 milliseconds."),
                            w!("Highlighting"),
                            MB_ICONWARNING,
                        );
                        SendMessageW(hwnd, WM_NEXTDLGCTL, GetDlgItem(hwnd, DURATION) as usize, 1);
                    }
                    return;
                }
                IDCANCEL => {
                    EndDialog(hwnd, 0);
                    return;
                }
                DEFAULTS => {
                    self.draft = Highlighting::default();
                    self.populate(hwnd, list);
                    SendMessageW(hwnd, WM_NEXTDLGCTL, list as usize, 1);
                    return;
                }
                ADD => {
                    let mut value = String::new();
                    if !query(hwnd, &mut value) {
                        return;
                    }
                    i = rules
                        .iter()
                        .take_while(|r| matches!(r.kind, Kind::Started | Kind::Exited))
                        .count();
                    rules.insert(
                        i,
                        Rule {
                            kind: Kind::Custom,
                            query: value,
                            enabled: true,
                            color: 0xcceaff,
                        },
                    );
                }
                _ if i >= rules.len() => return,
                EDIT if rules[i].kind == Kind::Custom => {
                    if !query(hwnd, &mut rules[i].query) {
                        return;
                    }
                }
                REMOVE if rules[i].kind == Kind::Custom => {
                    rules.remove(i);
                    SendMessageW(list, LVM_DELETEITEM, i, 0);
                    i = i.min(rules.len().saturating_sub(1));
                }
                UP if i > 0 => {
                    rules.swap(i, i - 1);
                    Self::row(list, i, &rules[i], false);
                    i -= 1;
                }
                DOWN if i + 1 < rules.len() => {
                    rules.swap(i, i + 1);
                    Self::row(list, i, &rules[i], false);
                    i += 1;
                }
                COLOR => {
                    let mut picker = CHOOSECOLORW {
                        lStructSize: size_of::<CHOOSECOLORW>() as u32,
                        hwndOwner: hwnd,
                        rgbResult: bgr(rules[i].color),
                        lpCustColors: self.palette.as_mut_ptr(),
                        Flags: CC_FULLOPEN | CC_RGBINIT,
                        ..Default::default()
                    };
                    if ChooseColorW(&mut picker) == 0 {
                        return;
                    }
                    rules[i].color = bgr(picker.rgbResult);
                }
                _ => return,
            }
            if id != REMOVE {
                Self::row(list, i, &rules[i], id == ADD);
            }
            if matches!(id, ADD | REMOVE) {
                columns(list);
            }
            self.select(hwnd, list, i);
            SendMessageW(hwnd, WM_NEXTDLGCTL, list as usize, 1);
        }
    }
}

unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    // SAFETY: the dialog borrows edit's RefCell. Notification structures are valid
    // only for this call, and only interpreted for the sending list and code.
    unsafe {
        if msg == WM_INITDIALOG {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp);
        } else if msg == WM_DPICHANGED {
            PostMessageW(hwnd, RESIZE_COLUMNS, 0, 0);
            return 0;
        } else if !matches!(msg, WM_COMMAND | WM_NOTIFY | RESIZE_COLUMNS) {
            return 0;
        }
        let list = GetDlgItem(hwnd, RULES);
        if msg == RESIZE_COLUMNS {
            columns(list);
            return 1;
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<Panel>;
        if state.is_null() {
            return 0;
        }
        if msg == WM_NOTIFY && lp != 0 {
            let header = &*(lp as *const NMHDR);
            if header.hwndFrom != list {
                return 0;
            }
            if header.code == NM_CUSTOMDRAW {
                let result = swatch(&*(lp as *const NMCUSTOMDRAW));
                SetWindowLongPtrW(hwnd, DWLP_MSGRESULT as i32, result);
                return 1;
            }
        }
        // Programmatic list updates emit synchronous change notifications too.
        let Ok(mut panel) = (*state).try_borrow_mut() else {
            return 0;
        };
        match msg {
            WM_INITDIALOG => {
                SetWindowTheme(list, w!("Explorer"), null());
                SendMessageW(
                    list,
                    LVM_SETEXTENDEDLISTVIEWSTYLE,
                    0,
                    (LVS_EX_CHECKBOXES
                        | LVS_EX_FULLROWSELECT
                        | LVS_EX_DOUBLEBUFFER
                        | LVS_EX_LABELTIP) as isize,
                );
                let col = LVCOLUMNW {
                    mask: LVCF_WIDTH,
                    ..Default::default()
                };
                for i in 0..2 {
                    SendMessageW(list, LVM_INSERTCOLUMNW, i, (&raw const col) as isize);
                }
                panel.populate(hwnd, list);
            }
            WM_COMMAND if wp >> 16 == BN_CLICKED as usize => panel.command(hwnd, list, wp as i32),
            WM_NOTIFY if lp != 0 => {
                let header = &*(lp as *const NMHDR);
                match header.code {
                    LVN_ITEMCHANGED => {
                        let event = &*(lp as *const NMLISTVIEW);
                        let changed = event.uNewState ^ event.uOldState;
                        let index = event.iItem as usize;
                        if changed & LVIS_STATEIMAGEMASK != 0
                            && let Some(rule) = panel.draft.rules.get_mut(index)
                        {
                            rule.enabled = event.uNewState & LVIS_STATEIMAGEMASK == 2 << 12;
                            panel.select(hwnd, list, index);
                        } else if changed & LVIS_SELECTED != 0 {
                            panel.buttons(hwnd, selected(list));
                        }
                    }
                    LVN_KEYDOWN => {
                        let key = (*(lp as *const NMLVKEYDOWN)).wVKey;
                        let id = match key {
                            VK_INSERT => ADD,
                            VK_F2 => EDIT,
                            VK_DELETE => REMOVE,
                            _ => return 0,
                        };
                        PostMessageW(hwnd, WM_COMMAND, id as usize, 0);
                    }
                    NM_DBLCLK | NM_RETURN => {
                        if header.code == NM_DBLCLK {
                            // iItem is unreliable outside the first column, including the swatch.
                            let mut hit = LVHITTESTINFO {
                                pt: (*(lp as *const NMITEMACTIVATE)).ptAction,
                                ..Default::default()
                            };
                            if SendMessageW(list, LVM_SUBITEMHITTEST, 0, (&raw mut hit) as isize)
                                < 0
                            {
                                return 0;
                            }
                        }
                        PostMessageW(hwnd, WM_COMMAND, COLOR as usize, 0);
                    }
                    _ => return 0,
                }
            }
            _ => return 0,
        }
    }
    1
}
