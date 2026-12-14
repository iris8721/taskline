use windows_sys::Win32::UI::WindowsAndMessaging::*;

// DLGTEMPLATE and each DLGITEMTEMPLATE must start on a DWORD boundary.
pub(super) struct Template(Vec<u32>);

impl Template {
    pub fn new(title: &str, width: u16, height: u16) -> Self {
        let mut t = Self(Vec::new());
        t.record(
            WS_POPUP | WS_CAPTION | WS_SYSMENU | (DS_MODALFRAME | DS_CENTER | DS_SETFONT) as u32,
            0,
            [0, 0, 0, width, height, 0, 0]
                .into_iter()
                .chain(title.encode_utf16())
                .chain([0, 9])
                .chain("Segoe UI".encode_utf16())
                .chain([0]),
        );
        t
    }
    fn record(&mut self, style: u32, ex: u32, mut words: impl Iterator<Item = u16>) {
        self.0.extend([style, ex]);
        while let Some(low) = words.next() {
            self.0
                .push(low as u32 | (words.next().unwrap_or(0) as u32) << 16);
        }
    }
    pub fn control(&mut self, id: i32, class: &str, text: &str, rect: [u16; 4], style: u32) {
        self.0[2] += 1; // cdit, followed by the zero x coordinate
        let edge = if matches!(class, "EDIT" | "SysListView32") {
            WS_EX_CLIENTEDGE
        } else {
            0
        };
        self.record(
            WS_CHILD | WS_VISIBLE | style,
            edge,
            rect.into_iter()
                .chain([id as u16])
                .chain(class.encode_utf16())
                .chain([0])
                .chain(text.encode_utf16())
                .chain([0, 0]),
        );
    }
    pub fn label(&mut self, rect: [u16; 4], text: &str) {
        self.control(-1, "STATIC", text, rect, 0);
    }
    pub fn button(&mut self, id: i32, x: u16, y: u16, width: u16, text: &str) {
        let style = if id == IDOK {
            BS_DEFPUSHBUTTON
        } else {
            BS_PUSHBUTTON
        };
        self.control(
            id,
            "BUTTON",
            text,
            [x, y, width, 14],
            WS_TABSTOP | style as u32,
        );
    }
    pub fn ok_cancel(&mut self, right: u16, y: u16) {
        self.button(IDOK, right - 105, y, 50, "OK");
        self.button(IDCANCEL, right - 50, y, 50, "Cancel");
    }
    pub fn ptr(&self) -> *const DLGTEMPLATE {
        self.0.as_ptr().cast()
    }
}
