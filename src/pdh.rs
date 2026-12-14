use std::{ffi::CStr, mem::size_of_val, ptr::null_mut};
use windows_sys::Win32::System::Performance::*;

const FORMAT: u32 = PDH_FMT_DOUBLE | 0x8000; // PDH_FMT_NOCAP100 permits CPU boost above nominal.
const MAX_BYTES: u32 = 16 * 1024 * 1024;

pub struct Query(PDH_HQUERY);

impl Query {
    pub fn open() -> Option<Self> {
        let mut handle = null_mut();
        // SAFETY: null selects the local computer; handle is a writable output slot.
        if unsafe { PdhOpenQueryA(std::ptr::null(), 0, &mut handle) } != 0 {
            return None;
        }
        Some(Self(handle))
    }

    pub fn add(&self, path: &CStr) -> PDH_HCOUNTER {
        let mut counter = null_mut();
        // SAFETY: the query owns the counter and the path is terminated.
        if unsafe { PdhAddEnglishCounterA(self.0, path.as_ptr().cast(), 0, &mut counter) } == 0 {
            counter
        } else {
            null_mut()
        }
    }

    pub fn collect(&mut self) -> bool {
        // SAFETY: this handle stays live until Drop.
        unsafe { PdhCollectQueryData(self.0) == 0 }
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: closing the owned query also releases its counters.
        unsafe { PdhCloseQuery(self.0) };
    }
}

fn valid(status: u32) -> bool {
    matches!(status, PDH_CSTATUS_NEW_DATA | PDH_CSTATUS_VALID_DATA)
}

fn value(raw: &PDH_FMT_COUNTERVALUE) -> Option<f64> {
    if !valid(raw.CStatus) {
        return None;
    }
    // SAFETY: both formatted reads request PDH_FMT_DOUBLE.
    let n = unsafe { raw.Anonymous.doubleValue };
    (n.is_finite() && n >= 0.).then_some(n)
}

pub fn scalar(counter: PDH_HCOUNTER) -> Option<f64> {
    if counter.is_null() {
        return None;
    }
    let mut raw = PDH_FMT_COUNTERVALUE::default();
    // SAFETY: the counter belongs to the caller's query and raw is writable.
    if unsafe { PdhGetFormattedCounterValue(counter, FORMAT, null_mut(), &mut raw) } != 0 {
        return None;
    }
    value(&raw)
}

// PDH returns records followed by their strings in the same aligned allocation.
fn items<T: Default>(
    buffer: &mut Vec<T>,
    mut read: impl FnMut(*mut T, &mut u32, &mut u32) -> u32,
) -> &[T] {
    let mut bytes = size_of_val(buffer.as_slice()) as u32;
    let mut count = 0;
    let status = if bytes == 0 {
        PDH_MORE_DATA
    } else {
        read(buffer.as_mut_ptr(), &mut bytes, &mut count)
    };
    if status == PDH_MORE_DATA {
        // Only the null-buffer request guarantees an accurate required size.
        bytes = 0;
        if read(null_mut(), &mut bytes, &mut count) != PDH_MORE_DATA
            || !(1..=MAX_BYTES).contains(&bytes)
        {
            return &[];
        }
        buffer.resize_with((bytes as usize).div_ceil(size_of::<T>()), T::default);
        if read(buffer.as_mut_ptr(), &mut bytes, &mut count) != 0 {
            return &[];
        }
    } else if status != 0 {
        return &[];
    }
    buffer.get(..count as usize).unwrap_or_default()
}

#[derive(Default)]
pub struct Raw(Vec<PDH_RAW_COUNTER_ITEM_A>);

impl Raw {
    pub fn read(&mut self, counter: PDH_HCOUNTER) -> impl Iterator<Item = (&str, u64, u64)> {
        items(&mut self.0, |ptr, bytes, count| {
            // SAFETY: ptr is null for sizing or aligned storage of at least bytes bytes.
            unsafe { PdhGetRawCounterArrayA(counter, bytes, count, ptr) }
        })
        .iter()
        .filter_map(|item| {
            let raw = &item.RawValue;
            if !valid(raw.CStatus) || item.szName.is_null() {
                return None;
            }
            // SAFETY: the name is terminated in the borrowed PDH allocation.
            let name = unsafe { CStr::from_ptr(item.szName.cast()) }
                .to_str()
                .ok()?;
            Some((
                name,
                raw.FirstValue.try_into().ok()?,
                raw.SecondValue as u64,
            ))
        })
    }
}

#[derive(Default)]
pub struct Formatted(Vec<PDH_FMT_COUNTERVALUE_ITEM_A>);

impl Formatted {
    pub fn read(&mut self, counter: PDH_HCOUNTER) -> impl Iterator<Item = (&str, Option<f64>)> {
        items(&mut self.0, |ptr, bytes, count| {
            // SAFETY: ptr is null for sizing or an aligned buffer matching FORMAT.
            unsafe { PdhGetFormattedCounterArrayA(counter, FORMAT, bytes, count, ptr) }
        })
        .iter()
        .filter_map(|item| {
            if item.szName.is_null() {
                return None;
            }
            // SAFETY: the name is terminated in the borrowed PDH allocation.
            let name = unsafe { CStr::from_ptr(item.szName.cast()) }
                .to_str()
                .ok()?;
            Some((name, value(&item.FmtValue)))
        })
    }
}
