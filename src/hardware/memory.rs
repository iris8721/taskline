use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, PERFORMANCE_INFORMATION};
use windows_sys::Win32::System::SystemInformation::{
    GetPhysicallyInstalledSystemMemory, GetSystemFirmwareTable,
};

use crate::telemetry::Memory;

pub(crate) struct Ram {
    installed: Option<u64>,
    dimms: Dimms,
}

#[derive(Default)]
struct Dimms {
    slots: Option<(u32, u32)>,
    speed: Option<u32>,
}

impl Default for Ram {
    fn default() -> Self {
        let mut kb = 0;
        // SAFETY: The output is a writable ULONGLONG.
        let ok = unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) };
        Self {
            installed: (ok != 0 && kb != 0)
                .then_some(kb)
                .and_then(|n| n.checked_mul(1024)),
            dimms: firmware().unwrap_or_default(),
        }
    }
}

impl Ram {
    pub(crate) fn sample(&self) -> Option<(u64, u64, Memory)> {
        let mut info = PERFORMANCE_INFORMATION::default();
        // SAFETY: The destination is a full PERFORMANCE_INFORMATION structure.
        if unsafe { GetPerformanceInfo(&mut info, size_of::<PERFORMANCE_INFORMATION>() as u32) }
            == 0
        {
            return None;
        }
        let bytes = |pages: usize| pages as u64 * info.PageSize as u64;
        let total = bytes(info.PhysicalTotal);
        let used = total.saturating_sub(bytes(info.PhysicalAvailable));
        let memory = Memory {
            commit: bytes(info.CommitTotal),
            limit: bytes(info.CommitLimit),
            cache: bytes(info.SystemCache),
            paged: bytes(info.KernelPaged),
            nonpaged: bytes(info.KernelNonpaged),
            installed: self.installed,
            speed_mt: self.dimms.speed,
            slots: self.dimms.slots,
        };
        Some((used, total, memory))
    }
}

fn firmware() -> Option<Dimms> {
    const RSMB: u32 = u32::from_be_bytes(*b"RSMB");
    // SAFETY: A null output with size zero requests the required byte count.
    let len = unsafe { GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0) };
    if len < 8 {
        return None;
    }
    let mut raw = vec![0; len as usize];
    // SAFETY: The allocation has exactly len writable bytes.
    if unsafe { GetSystemFirmwareTable(RSMB, 0, raw.as_mut_ptr(), len) } != len {
        return None;
    }
    let length = u32::from_le_bytes(raw[4..8].try_into().ok()?) as usize;
    parse(raw[8..].get(..length)?)
}

fn word(record: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        record.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn speed(record: &[u8]) -> Option<u32> {
    let (value, extended) = match word(record, 0x20) {
        Some(speed) => (speed, 0x58),
        None => (word(record, 0x15)?, 0x54),
    };
    let mt = match value {
        0xffff => u32::from_le_bytes(record.get(extended..extended + 4)?.try_into().ok()?),
        other => u32::from(other),
    };
    (mt != 0).then_some(mt)
}

fn parse(mut table: &[u8]) -> Option<Dimms> {
    let mut arrays = Vec::new();
    let mut devices = Vec::new();
    let mut total = 0u32;
    while !table.is_empty() && table[0] != 127 {
        let len = usize::from(*table.get(1)?);
        if len < 4 {
            return None;
        }
        let record = table.get(..len)?;
        match record[0] {
            // Type 16: only include physical arrays used for system memory.
            16 if *record.get(5)? == 3 => {
                arrays.push(word(record, 2)?);
                total += u32::from(word(record, 0x0d)?);
            }
            17 => devices.push(record),
            _ => {}
        }
        let strings = &table[len..];
        let end = strings.windows(2).position(|w| w == [0, 0])?;
        table = &strings[end + 2..];
    }
    let mut used = 0;
    let mut slowest = None;
    for record in devices {
        if arrays.contains(&word(record, 4)?) && word(record, 0x0c)? != 0 {
            used += 1;
            if let Some(mt) = speed(record) {
                slowest = Some(mt.min(slowest.unwrap_or(mt)));
            }
        }
    }
    Some(Dimms {
        slots: (used > 0 && used <= total).then_some((used, total)),
        speed: slowest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module(array: u8, size: u16, configured: u16) -> Vec<u8> {
        let mut record = vec![0; 0x5c + 2];
        record[..5].copy_from_slice(&[17, 0x5c, 0, 0, array]);
        record[12..14].copy_from_slice(&size.to_le_bytes());
        record[0x15..0x17].copy_from_slice(&7200u16.to_le_bytes());
        record[0x20..0x22].copy_from_slice(&configured.to_le_bytes());
        record
    }

    #[test]
    fn counts_system_slots_including_empty_sockets_and_skips_other_arrays() {
        let mut table = module(7, 0x7fff, 5600);
        table.extend(module(7, 8192, 5200));
        table.extend(module(7, 0, 2400));
        table.extend(module(8, 256, 800));
        table.extend([16, 15, 7, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 3, 0, b'A', 0, 0]);
        table.extend([16, 15, 8, 0, 3, 4, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
        let dimms = parse(&table).unwrap();
        assert_eq!(dimms.slots, Some((2, 3)));
        assert_eq!(dimms.speed, Some(5200));
        assert!(parse(&table[..table.len() - 1]).is_none());
    }

    #[test]
    fn extended_configured_speed_is_not_the_sentinel_or_rated_speed() {
        let mut record = module(7, 8192, u16::MAX);
        assert_eq!(speed(&record[..0x58]), None);
        record[0x58..0x5c].copy_from_slice(&80_000u32.to_le_bytes());
        assert_eq!(speed(&record), Some(80_000));
        assert_eq!(speed(&module(7, 8192, 0)), None);
    }
}
