use super::Pixels;
use crate::shell::wide;
use std::{ptr::null_mut, sync::Arc};
use windows::{
    Win32::{
        Foundation::SIZE,
        UI::Shell::{
            IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_ICONONLY, SIIGBF_SCALEUP,
        },
    },
    core::PCWSTR,
};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Gdi::*,
    UI::{Controls::*, HiDpi::GetDpiForWindow, Shell::ExtractIconExW, WindowsAndMessaging::*},
};

const SIDE: i32 = 16;
const BYTES: usize = (SIDE * SIDE * 4) as usize;

fn info() -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIDE,
            biHeight: -SIDE,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..Default::default()
        },
        ..Default::default()
    }
}

struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: This bitmap is owned, and is not selected into a DC on drop.
        unsafe { DeleteObject(self.0) };
    }
}

struct Dib {
    bitmap: Bitmap,
    bytes: *mut [u8],
}

impl Dib {
    fn new(side: i32) -> Option<Self> {
        let mut bits = null_mut();
        let mut format = info();
        format.bmiHeader.biWidth = side;
        format.bmiHeader.biHeight = -side;
        // SAFETY: The top-down square DIB has four bytes per pixel and no row padding.
        let bitmap = unsafe {
            CreateDIBSection(
                null_mut(),
                &format,
                DIB_RGB_COLORS,
                &mut bits,
                null_mut(),
                0,
            )
        };
        if bitmap.is_null() {
            return None;
        }
        Some(Self {
            bitmap: Bitmap(bitmap),
            bytes: std::ptr::slice_from_raw_parts_mut(bits.cast(), (side * side * 4) as usize),
        })
    }
}

fn scale_pixels(src: &[u8], out: &mut [u8], side: usize) {
    if side == SIDE as usize {
        out.copy_from_slice(src);
        return;
    }
    let axis = |n: usize| {
        let t = ((n as f32 + 0.5) * SIDE as f32 / side as f32 - 0.5).clamp(0., (SIDE - 1) as f32);
        (
            t as usize,
            (t as usize + 1).min(SIDE as usize - 1),
            t.fract(),
        )
    };
    for (i, pixel) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x0, x1, dx) = axis(i % side);
        let (y0, y1, dy) = axis(i / side);
        for (channel, v) in pixel.iter_mut().enumerate() {
            let get = |x: usize, y: usize| src[(y * SIDE as usize + x) * 4 + channel] as f32;
            let row = |y| get(x0, y) * (1. - dx) + get(x1, y) * dx;
            *v = (row(y0) * (1. - dy) + row(y1) * dy).round() as u8;
        }
    }
}

pub(super) struct Images {
    list: HIMAGELIST,
    side: i32,
    pub(super) fallback: i32,
    free: Vec<i32>,
}

impl Images {
    pub(super) fn new(control: HWND) -> Self {
        let mut fallback = I_IMAGENONE;
        // SAFETY: GetDpiForWindow returns zero for a missing window.
        let side = ((unsafe { GetDpiForWindow(control) }.clamp(96, 768) as i32 * SIDE) + 48) / 96;
        // SAFETY: LVS_SHAREIMAGELISTS leaves ownership here. The list copies the
        // shared application icon, and the control borrows the list until teardown.
        let list = unsafe {
            let list = ImageList_Create(side, side, ILC_COLOR32, 64, 64);
            if list != 0 {
                let icon = LoadIconW(null_mut(), IDI_APPLICATION);
                if !icon.is_null() && ImageList_ReplaceIcon(list, -1, icon) == 0 {
                    fallback = 0;
                }
                SendMessageW(control, LVM_SETIMAGELIST, LVSIL_SMALL as usize, list);
            }
            list
        };
        Self {
            list,
            side,
            fallback,
            free: Vec::new(),
        }
    }

    pub(super) fn rescale(&mut self, control: HWND) -> bool {
        let replacement = Self::new(control);
        // On allocation failure the control still borrows the old list.
        if replacement.list == 0 {
            return false;
        }
        *self = replacement;
        true
    }

    pub(super) fn insert(&mut self, data: &[u8]) -> i32 {
        if self.list == 0 || data.len() != BYTES {
            return self.fallback;
        }
        let Some(dib) = Dib::new(self.side) else {
            return self.fallback;
        };
        // SAFETY: This DIB is exclusively owned here. The list copies its data
        // synchronously; reusing slots never shifts indices in an active report.
        unsafe {
            scale_pixels(data, &mut *dib.bytes, self.side as usize);
            if let Some(&index) = self.free.last() {
                if ImageList_Replace(self.list, index, dib.bitmap.0, null_mut()) != 0 {
                    self.free.pop();
                    return index;
                }
            } else {
                let index = ImageList_Add(self.list, dib.bitmap.0, null_mut());
                if index >= 0 {
                    return index;
                }
            }
        }
        self.fallback
    }

    pub(super) fn release(&mut self, index: i32) {
        if index != self.fallback {
            self.free.push(index);
        }
    }
}

impl Drop for Images {
    fn drop(&mut self) {
        if self.list != 0 {
            // SAFETY: The control did not take ownership of this private list.
            unsafe { ImageList_Destroy(self.list) };
        }
    }
}

fn package_id(id: &str) -> bool {
    let Some((family, app)) = id.split_once('!') else {
        return false;
    };
    id.len() <= 130
        && family.contains('_')
        && [family, app].into_iter().all(|s| {
            s.bytes().any(|b| b.is_ascii_alphanumeric())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

pub(super) fn packaged(id: &str) -> Option<Pixels> {
    if !package_id(id) {
        return None;
    }
    let name = wide(&format!(r"shell:AppsFolder\{id}"));
    let size = SIZE { cx: SIDE, cy: SIDE };
    // SAFETY: COM is initialized on this worker. The validated identifier can
    // only name an AppsFolder item. GetImage returns an owned bitmap.
    let bitmap = unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None).ok()?;
        Bitmap(
            factory
                .GetImage(size, SIIGBF_ICONONLY | SIIGBF_SCALEUP)
                .ok()?
                .0,
        )
    };
    let mut pixels = [0; BYTES];
    // SAFETY: GetDIBits converts the unselected bitmap to the requested format.
    // Our output has room for SIDE scanlines of SIDE 32-bit pixels.
    let rows = unsafe {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let rows = GetDIBits(
            dc,
            bitmap.0,
            0,
            SIDE as u32,
            pixels.as_mut_ptr().cast(),
            &mut info(),
            DIB_RGB_COLORS,
        );
        DeleteDC(dc);
        rows
    };
    if rows != SIDE || !pixels.as_chunks::<4>().0.iter().any(|p| p[3] != 0) {
        return None;
    }
    Some(Arc::from(pixels))
}

pub(super) fn extract(path: &[u16], index: i32) -> Option<Pixels> {
    let dib = Dib::new(SIDE)?;
    let mut black = [0; BYTES];
    let mut icon = null_mut();
    // SAFETY: The validated local path is terminated. Extraction requests one
    // small icon resource, not an executable module or a file type handler.
    if unsafe { ExtractIconExW(path.as_ptr(), index, null_mut(), &mut icon, 1) } != 1
        || icon.is_null()
    {
        return None;
    }
    // SAFETY: Both GDI draws target our private DIB. Flush before accessing its
    // storage and release all handles before returning, including on draw failure.
    unsafe {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            DestroyIcon(icon);
            return None;
        }
        let old = SelectObject(dc, dib.bitmap.0);
        let draw = |color| {
            (&mut *dib.bytes).fill(color);
            DrawIconEx(dc, 0, 0, icon, SIDE, SIDE, 0, null_mut(), DI_NORMAL) != 0 && GdiFlush() != 0
        };
        let success = !old.is_null() && draw(0) && {
            black.copy_from_slice(&*dib.bytes);
            draw(255)
        };
        if !old.is_null() {
            SelectObject(dc, old);
        }
        DeleteDC(dc);
        DestroyIcon(icon);
        if !success {
            return None;
        }
        // Recover alpha from the two backgrounds, including legacy AND-mask icons.
        let white = (&*dib.bytes).as_chunks::<4>().0;
        for (pixel, light) in black.as_chunks_mut::<4>().0.iter_mut().zip(white) {
            pixel[3] = 255 - light[0].saturating_sub(pixel[0]);
        }
    }
    Some(Arc::from(black))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_pixels_keep_alpha_and_colour_together_at_fractional_dpi() {
        let mut src = [0; super::BYTES];
        for row in src.as_chunks_mut::<64>().0 {
            row[32..].as_chunks_mut::<4>().0.fill([0, 0, 255, 255]);
        }
        let mut scaled = [0; 24 * 24 * 4];
        super::scale_pixels(&src, &mut scaled, 24);
        for row in scaled.as_chunks::<96>().0 {
            assert_eq!(row[3], 0);
            assert_eq!(row[95], 255);
            assert!((1..255).contains(&row[47]));
            assert!(row.as_chunks::<4>().0.iter().all(|p| p[2] == p[3]));
        }
    }

    #[test]
    fn apps_folder_names_cannot_escape_the_package_namespace() {
        assert!(package_id("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));
        for id in [
            r"Vendor_1!App\..\other",
            r"Vendor_1!shell:Desktop",
            "Vendor_1!App\0extra",
            "Vendor_1!!App",
            "Vendor_1!",
        ] {
            assert!(!package_id(id));
        }
    }
}
