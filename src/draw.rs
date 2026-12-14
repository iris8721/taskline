use std::io;
use windows_sys::Win32::{
    Foundation::{COLORREF, POINT, RECT},
    Graphics::Gdi::*,
};
use windows_sys::core::w;

pub type Color = u32;

pub fn bgr(rgb: Color) -> COLORREF {
    rgb.swap_bytes() >> 8
}

#[derive(Clone, Copy, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

pub const fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect { x, y, w, h }
}

impl Rect {
    pub fn contains(self, x: i32, y: i32) -> bool {
        (self.x..self.x + self.w).contains(&x) && (self.y..self.y + self.h).contains(&y)
    }
    pub fn inset(self, dx: i32, dy: i32) -> Self {
        rect(self.x + dx, self.y + dy, self.w - 2 * dx, self.h - 2 * dy)
    }
}

#[derive(Clone, Copy)]
pub struct Scale(pub i32);

impl Scale {
    pub fn px(self, n: i32) -> i32 {
        (n * self.0 + 48) / 96
    }
    pub fn units(self, n: i32) -> i32 {
        (n * 96 + self.0 / 2) / self.0
    }
    fn bounds(self, r: Rect) -> RECT {
        RECT {
            left: self.px(r.x),
            top: self.px(r.y),
            right: self.px(r.x + r.w),
            bottom: self.px(r.y + r.h),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Face {
    Body,
    Bold,
    Small,
    Heading,
}

pub struct Fonts([HFONT; 4]);

impl Fonts {
    pub fn new(scale: Scale) -> Self {
        let mut fonts = Self([std::ptr::null_mut(); 4]);
        for (font, (height, weight)) in
            fonts
                .0
                .iter_mut()
                .zip([(14, 400), (14, 600), (13, 400), (26, 400)])
        {
            // SAFETY: the family name is static and NUL-terminated.
            *font = unsafe {
                CreateFontW(
                    -scale.px(height),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    0,
                    0,
                    CLEARTYPE_QUALITY as u32,
                    0,
                    w!("Segoe UI"),
                )
            };
        }
        fonts
    }
    pub fn get(&self, face: Face) -> HFONT {
        let font = self.0[face as usize];
        if font.is_null() {
            // SAFETY: the stock font is borrowed, never stored among our owned fonts.
            unsafe { GetStockObject(DEFAULT_GUI_FONT) }
        } else {
            font
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for &font in self.0.iter().filter(|font| !font.is_null()) {
            // SAFETY: the controls and backbuffer have released these owned fonts.
            unsafe {
                DeleteObject(font);
            }
        }
    }
}

pub struct Surface<'a> {
    dc: HDC,
    bitmap: HBITMAP,
    scale: Scale,
    fonts: &'a Fonts,
    text: Vec<u16>,
    points: Vec<POINT>,
}

impl<'a> Surface<'a> {
    pub fn new(
        target: HDC,
        width: i32,
        height: i32,
        scale: Scale,
        fonts: &'a Fonts,
    ) -> io::Result<Self> {
        // SAFETY: target is the current paint DC; the bitmap is selected only into our private DC.
        unsafe {
            let dc = CreateCompatibleDC(target);
            if dc.is_null() {
                return Err(io::Error::last_os_error());
            }
            let bitmap = CreateCompatibleBitmap(target, width, height);
            if bitmap.is_null() {
                let e = io::Error::last_os_error();
                DeleteDC(dc);
                return Err(e);
            }
            let surface = Self {
                dc,
                bitmap,
                scale,
                fonts,
                text: Vec::with_capacity(96),
                points: Vec::new(),
            };
            if SelectObject(dc, bitmap).is_null()
                || SelectObject(dc, GetStockObject(DC_PEN)).is_null()
                || SetBkMode(dc, TRANSPARENT as i32) == 0
            {
                return Err(io::Error::other("Could not initialize the drawing surface"));
            }
            Ok(surface)
        }
    }
    pub fn present(&self, target: HDC, width: i32, height: i32) {
        // SAFETY: both DCs are live for this paint operation and use the same pixel dimensions.
        unsafe {
            BitBlt(target, 0, 0, width, height, self.dc, 0, 0, SRCCOPY);
        }
    }
    pub fn fill(&self, r: Rect, color: Color) {
        let bounds = self.scale.bounds(r);
        // SAFETY: DC_BRUSH is a stock brush whose color belongs to this DC.
        unsafe {
            SetDCBrushColor(self.dc, bgr(color));
            FillRect(self.dc, &bounds, GetStockObject(DC_BRUSH));
        }
    }
    pub fn text_width(&mut self, text: &str, face: Face) -> i32 {
        self.text.clear();
        self.text.extend(text.encode_utf16());
        let mut bounds = RECT::default();
        // SAFETY: DT_CALCRECT measures the exact font and code units used by label.
        unsafe {
            SelectObject(self.dc, self.fonts.get(face));
            DrawTextW(
                self.dc,
                self.text.as_ptr(),
                self.text.len() as i32,
                &mut bounds,
                DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
            );
        }
        self.scale.units(bounds.right)
    }
    pub fn label(&mut self, r: Rect, text: &str, color: Color, face: Face, align: u32) {
        if text.is_empty() || r.w <= 0 || r.h <= 0 {
            return;
        }
        self.text.clear();
        self.text.extend(text.encode_utf16());
        let mut bounds = self.scale.bounds(r);
        // SAFETY: DrawTextW receives an explicit code-unit count, never DT_MODIFYSTRING.
        unsafe {
            SelectObject(self.dc, self.fonts.get(face));
            SetTextColor(self.dc, bgr(color));
            DrawTextW(
                self.dc,
                self.text.as_ptr(),
                self.text.len() as i32,
                &mut bounds,
                (align & (DT_RIGHT | DT_CENTER))
                    | DT_END_ELLIPSIS
                    | DT_SINGLELINE
                    | DT_VCENTER
                    | DT_NOPREFIX,
            );
        }
    }
    pub fn line(&mut self, color: Color, coords: impl IntoIterator<Item = (i32, i32)>) {
        self.points.clear();
        let scale = self.scale;
        self.points.extend(coords.into_iter().map(|(x, y)| POINT {
            x: scale.px(x),
            y: scale.px(y),
        }));
        if self.points.len() >= 2 {
            // SAFETY: the point array outlives the call, and DC_PEN is selected.
            unsafe {
                SetDCPenColor(self.dc, bgr(color));
                Polyline(self.dc, self.points.as_ptr(), self.points.len() as i32);
            }
        }
    }
}

impl Drop for Surface<'_> {
    fn drop(&mut self) {
        // SAFETY: deleting the private DC deselects the buffer and all borrowed fonts.
        unsafe {
            DeleteDC(self.dc);
            DeleteObject(self.bitmap);
        }
    }
}
