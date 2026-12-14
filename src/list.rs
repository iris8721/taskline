use crate::{
    draw::{Scale, bgr},
    report::{Cell, Key},
    shell::wide,
    view::View,
};
use std::fmt::Write;
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::{DC_BRUSH, FillRect, GetStockObject, SetDCBrushColor},
    UI::{Controls::*, WindowsAndMessaging::*},
};

unsafe fn write_text(text: &str, out: *mut u16, capacity: i32) {
    let limit = capacity as usize - 1;
    let mut len = 0;
    // SAFETY: the caller provides capacity writable units, including the terminator.
    unsafe {
        for unit in text.encode_utf16().take(limit) {
            if len + 1 == limit && (0xd800..=0xdbff).contains(&unit) {
                break;
            }
            out.add(len).write(unit);
            len += 1;
        }
        out.add(len).write(0);
    }
}

pub struct List {
    hwnd: HWND,
    text: String,
}
impl List {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            text: String::with_capacity(128),
        }
    }
    pub fn header(&self) -> HWND {
        // SAFETY: list is a report control with an owned header.
        unsafe { SendMessageW(self.hwnd, LVM_GETHEADER, 0, 0) as HWND }
    }
    pub fn columns(&self, v: &View, scale: Scale, widths: &[i32], order: &[i32]) {
        // SAFETY: column strings and arrays remain valid throughout synchronous list messages.
        unsafe {
            SendMessageW(self.hwnd, WM_SETREDRAW, 0, 0);
            while SendMessageW(self.hwnd, LVM_DELETECOLUMN, 0, 0) != 0 {}
            for (i, column) in v.report.columns.iter().enumerate() {
                let mut title = wide(column.name);
                let col = LVCOLUMNW {
                    mask: LVCF_WIDTH | LVCF_TEXT | LVCF_FMT | LVCF_SUBITEM,
                    fmt: if column.right {
                        LVCFMT_RIGHT
                    } else {
                        LVCFMT_LEFT
                    },
                    cx: scale.px(widths.get(i).copied().unwrap_or(column.width)),
                    pszText: title.as_mut_ptr(),
                    iSubItem: i as i32,
                    ..Default::default()
                };
                SendMessageW(self.hwnd, LVM_INSERTCOLUMNW, i, (&raw const col) as isize);
            }
            if !order.is_empty() {
                SendMessageW(
                    self.hwnd,
                    LVM_SETCOLUMNORDERARRAY,
                    order.len(),
                    order.as_ptr() as isize,
                );
            }
            self.arrow(v);
            SendMessageW(self.hwnd, WM_SETREDRAW, 1, 0);
        }
    }
    pub fn arrow(&self, v: &View) {
        let order = v.order();
        let header = self.header();
        // SAFETY: each HDITEMW is valid for the duration of the message.
        unsafe {
            for i in 0..v.report.columns.len() {
                let mut item = HDITEMW {
                    mask: HDI_FORMAT,
                    ..Default::default()
                };
                SendMessageW(header, HDM_GETITEMW, i, (&raw mut item) as isize);
                item.fmt &= !(HDF_SORTUP | HDF_SORTDOWN);
                if order.column == i {
                    item.fmt |= if order.ascending {
                        HDF_SORTUP
                    } else {
                        HDF_SORTDOWN
                    };
                }
                SendMessageW(header, HDM_SETITEMW, i, (&raw const item) as isize);
            }
        }
    }
    pub fn selected(&self) -> Option<usize> {
        // SAFETY: this message returns an item index or -1.
        let i = unsafe {
            SendMessageW(
                self.hwnd,
                LVM_GETNEXTITEM,
                usize::MAX,
                LVNI_SELECTED as isize,
            )
        };
        usize::try_from(i).ok()
    }
    pub fn update(&self, v: &View, top: bool) {
        let rows = &v.report.rows;
        let selected = v
            .page()
            .selected
            .as_ref()
            .and_then(|key| rows.iter().position(|r| r.key == *key));
        // SAFETY: item count matches the owner-data vector. Only selection state is held by the control.
        unsafe {
            SendMessageW(
                self.hwnd,
                LVM_SETITEMCOUNT,
                rows.len(),
                (LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize,
            );
            if self.selected() != selected {
                let mut item = LVITEMW {
                    stateMask: LVIS_SELECTED | LVIS_FOCUSED,
                    ..Default::default()
                };
                SendMessageW(
                    self.hwnd,
                    LVM_SETITEMSTATE,
                    usize::MAX,
                    (&raw const item) as isize,
                );
                if let Some(i) = selected {
                    item.state = item.stateMask;
                    SendMessageW(self.hwnd, LVM_SETITEMSTATE, i, (&raw const item) as isize);
                }
            }
            if top && !rows.is_empty() {
                SendMessageW(self.hwnd, LVM_ENSUREVISIBLE, 0, 0);
            }
            windows_sys::Win32::Graphics::Gdi::InvalidateRect(self.hwnd, std::ptr::null(), 0);
        }
    }
    pub fn display(&mut self, v: &View, info: &mut NMLVDISPINFOW) {
        let item = &mut info.item;
        let Some(row) = v.report.rows.get(item.iItem as usize) else {
            return;
        };
        if item.mask & LVIF_IMAGE != 0 {
            item.iImage = if row.icon < 0 { -2 } else { row.icon };
        }
        if item.mask & LVIF_INDENT != 0 {
            item.iIndent = row.depth.min(32) as i32;
        }
        if item.mask & LVIF_TEXT == 0 || item.cchTextMax <= 0 || item.pszText.is_null() {
            return;
        }
        self.text.clear();
        if item.iSubItem == 0 && row.branch {
            self.text.push_str(if row.expanded { "▾  " } else { "▸  " });
        }
        if let Some(cell) = row.cells.get(item.iSubItem as usize) {
            if matches!(row.key, Key::Group(_))
                && matches!(cell,Cell::Gpu(n) if n.value().is_some())
            {
                self.text.push_str("max ");
            }
            let _ = write!(self.text, "{cell}");
        }
        if item.iSubItem == 0 && row.exited {
            self.text.push_str(" (exited)");
        }
        // SAFETY: LVN_GETDISPINFOW supplies the checked, nonempty output buffer.
        unsafe { write_text(&self.text, item.pszText, item.cchTextMax) };
    }
    pub fn tip(&mut self, v: &View, tip: &mut NMLVGETINFOTIPW) {
        let Some(row) = v.report.rows.get(tip.iItem as usize) else {
            return;
        };
        if tip.pszText.is_null() || tip.cchTextMax <= 0 {
            return;
        }
        let note = row.gpu_note();
        if row.highlight.is_none() && note.is_none() {
            return;
        }
        self.text.clear();
        let _ = write!(self.text, "{}", row.cells[0]);
        if let Some(mark) = &row.highlight {
            let origin = if matches!(row.key, Key::Group(_)) {
                "Matching group member"
            } else {
                "Highlight"
            };
            let _ = write!(self.text, "\r\n{origin}: {}", mark.reason);
        }
        if let Some(note) = note {
            let _ = write!(self.text, "\r\n{note}");
        }
        if row.exited {
            self.text
                .push_str("\r\nLast recorded values. Process no longer running.");
        }
        // SAFETY: LVN_GETINFOTIPW supplies the checked, nonempty output buffer.
        unsafe { write_text(&self.text, tip.pszText, tip.cchTextMax) };
    }
    pub fn draw(&self, v: &View, draw: &mut NMLVCUSTOMDRAW) -> LRESULT {
        let stage = draw.nmcd.dwDrawStage;
        if stage == CDDS_PREPAINT {
            return CDRF_NOTIFYITEMDRAW as isize;
        }
        let Some(row) = v.report.rows.get(draw.nmcd.dwItemSpec) else {
            return CDRF_DODEFAULT as isize;
        };
        // Explorer can set CDIS_SELECTED on unselected owner-data rows.
        if v.page().selected.as_ref() == Some(&row.key) {
            return CDRF_DODEFAULT as isize;
        }
        if stage == CDDS_ITEMPREPAINT || stage == CDDS_ITEMPREPAINT | CDDS_SUBITEM {
            if let Some(mark) = &row.highlight {
                let color = mark.color;
                let light = (color >> 16) * 299 + ((color >> 8) & 255) * 587 + (color & 255) * 114;
                draw.clrTextBk = bgr(color);
                draw.clrText = if light >= 140000 { 0x131313 } else { 0xffffff };
                if stage == CDDS_ITEMPREPAINT {
                    // SAFETY: the report supplies a clipped DC and row bounds for this paint stage.
                    unsafe {
                        let dc = draw.nmcd.hdc;
                        let old = SetDCBrushColor(dc, draw.clrTextBk);
                        FillRect(dc, &draw.nmcd.rc, GetStockObject(DC_BRUSH));
                        SetDCBrushColor(dc, old);
                    }
                    return CDRF_NOTIFYSUBITEMDRAW as isize;
                }
                return CDRF_NEWFONT as isize;
            }
            if stage == CDDS_ITEMPREPAINT {
                return CDRF_NOTIFYSUBITEMDRAW as isize;
            }
        }
        if stage == CDDS_ITEMPREPAINT | CDDS_SUBITEM {
            let cell = row.cells.get(draw.iSubItem as usize);
            let usage = match cell {
                Some(Cell::Percent(n)) => *n / 100.,
                Some(Cell::Bytes(n)) => *n as f32 / 4_294_967_296.,
                Some(Cell::Rate(n)) => *n as f32 / 104_857_600.,
                _ => return CDRF_DODEFAULT as isize,
            }
            .clamp(0., 1.)
            .sqrt();
            draw.clrTextBk =
                bgr(0xff0000 | ((249 - (usage * 70.) as u32) << 8) | (220 - (usage * 158.) as u32));
        }
        CDRF_DODEFAULT as isize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_list_text_keeps_surrogate_pairs_intact() {
        for (capacity, expected) in [(1, ""), (3, "A"), (4, "A\u{1d11e}")] {
            let mut out = [u16::MAX; 5];
            // SAFETY: capacity is positive and smaller than the buffer.
            unsafe { write_text("A\u{1d11e}B", out.as_mut_ptr(), capacity) };
            let end = out.iter().position(|&unit| unit == 0).unwrap();
            assert_eq!(String::from_utf16(&out[..end]).unwrap(), expected);
            assert_eq!(out[capacity as usize], u16::MAX);
        }
    }
}
