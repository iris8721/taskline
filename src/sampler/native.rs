use std::ffi::c_void;
use std::io;
use std::mem::size_of_val;
use std::slice;

use windows_sys::Win32::Foundation::{
    RtlNtStatusToDosError, STATUS_BUFFER_TOO_SMALL, STATUS_INFO_LENGTH_MISMATCH,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetActiveProcessorGroupCount;
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_THREAD_INFORMATION;

use super::Core;

const SYSTEM_PROCESS_INFORMATION: i32 = 5;
const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION: i32 = 8;

#[cfg_attr(
    target_arch = "x86",
    link(name = "ntdll", kind = "raw-dylib", import_name_type = "undecorated")
)]
#[cfg_attr(not(target_arch = "x86"), link(name = "ntdll", kind = "raw-dylib"))]
unsafe extern "system" {
    fn NtQuerySystemInformation(
        class: i32,
        output: *mut c_void,
        bytes: u32,
        returned: *mut u32,
    ) -> i32;
    fn NtQuerySystemInformationEx(
        class: i32,
        input: *const c_void,
        input_bytes: u32,
        output: *mut c_void,
        bytes: u32,
        returned: *mut u32,
    ) -> i32;
}

// Fixed SYSTEM_PROCESS_INFORMATION prefix before the variable thread array.
#[repr(C)]
#[cfg_attr(test, derive(Default))]
pub(super) struct ProcessInfo {
    next: u32,
    pub threads: u32,
    _private_faults_cycles: [u64; 3],
    pub created: u64,
    pub user: u64,
    pub kernel: u64,
    image_len: u16,
    _image_capacity: u16,
    image_address: usize,
    _priority: i32,
    pub pid: usize,
    pub parent_pid: usize,
    pub handles: u32,
    _session: u32,
    _key: usize,
    _peak_virtual: usize,
    _virtual: usize,
    _faults: u32,
    _peak_working_set: usize,
    pub working_set: usize,
    _quota_pagefile_private: [usize; 7],
    _operations: [u64; 3],
    pub read: u64,
    pub write: u64,
    _other: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorInfo {
    idle: u64,
    kernel: u64,
    user: u64,
    _dpc: u64,
    _interrupt: u64,
    _interrupt_count: u32,
    _spare: u32,
}

const _: () = {
    assert!(
        size_of::<ProcessInfo>()
            == if cfg!(target_pointer_width = "64") {
                256
            } else {
                184
            }
    );
    assert!(size_of::<ProcessorInfo>() == 48);
};

fn nt_error(status: i32) -> io::Error {
    // SAFETY: NTSTATUS is passed by value.
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}

pub(super) fn memory() -> io::Result<(u64, u64)> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: status has the required size field and is writable for the call.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        status.ullTotalPhys - status.ullAvailPhys,
        status.ullTotalPhys,
    ))
}

pub(super) fn read_cores(cores: &mut Vec<Core>) -> io::Result<()> {
    // SAFETY: No arguments or caller preconditions.
    let groups = unsafe { GetActiveProcessorGroupCount() };
    if groups == 0 {
        return Err(io::Error::last_os_error());
    }
    cores.clear();
    // A processor group contains at most 64 logical processors.
    let mut info = [ProcessorInfo::default(); 64];
    for group in 0..groups {
        let mut returned = 0;
        // SAFETY: The class expects a USHORT group and a writable, aligned array of
        // SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION. Both live through the call.
        let status = unsafe {
            NtQuerySystemInformationEx(
                SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION,
                (&raw const group).cast(),
                size_of_val(&group) as u32,
                info.as_mut_ptr().cast(),
                size_of_val(&info) as u32,
                &mut returned,
            )
        };
        if status < 0 {
            return Err(nt_error(status));
        }
        let len = returned as usize;
        if len == 0 || len > size_of_val(&info) || !len.is_multiple_of(size_of::<ProcessorInfo>()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid CPU table size",
            ));
        }
        cores.extend(
            info[..len / size_of::<ProcessorInfo>()]
                .iter()
                .map(|p| Core {
                    group,
                    idle: p.idle,
                    kernel: p.kernel,
                    user: p.user,
                }),
        );
    }
    Ok(())
}

pub(super) fn process_table(buffer: &mut Vec<u64>) -> io::Result<&[u8]> {
    loop {
        let bytes = size_of_val(buffer.as_slice());
        let mut returned = 0;
        // SAFETY: u64 storage provides aligned, writable space for exactly `bytes`;
        // a zero-length first query requests the required size. No pointer is retained.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_INFORMATION,
                buffer.as_mut_ptr().cast(),
                bytes as u32,
                &mut returned,
            )
        };
        let len = returned as usize;
        if status == STATUS_INFO_LENGTH_MISMATCH || status == STATUS_BUFFER_TOO_SMALL {
            // Leave room for threads and processes created between queries.
            let needed = len.max(bytes);
            let words = needed
                .saturating_add(needed / 4)
                .max(65536)
                .div_ceil(size_of::<u64>());
            if words > u32::MAX as usize / size_of::<u64>() {
                return Err(nt_error(status));
            }
            buffer
                .try_reserve_exact(words - buffer.len())
                .map_err(io::Error::other)?;
            buffer.resize(words, 0);
            continue;
        }
        if status < 0 {
            return Err(nt_error(status));
        }
        if len > bytes {
            return Err(invalid_table());
        }
        // SAFETY: All buffer words are initialized, and len is bounded by their byte size.
        return Ok(unsafe { slice::from_raw_parts(buffer.as_ptr().cast(), len) });
    }
}

fn invalid_table() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid Windows process table")
}

pub(super) fn visit(
    mut table: &[u8],
    mut visit: impl FnMut(&ProcessInfo, &[u16], &[SYSTEM_THREAD_INFORMATION]),
) -> io::Result<()> {
    loop {
        let ptr = table.as_ptr().cast::<ProcessInfo>();
        if table.len() < size_of::<ProcessInfo>() || !ptr.is_aligned() {
            return Err(invalid_table());
        }
        // SAFETY: The complete, aligned header is in table, and all fields are integers.
        let entry = unsafe { &*ptr };
        let next = entry.next as usize;
        let len = if next == 0 { table.len() } else { next };
        if len < size_of::<ProcessInfo>() || len > table.len() {
            return Err(invalid_table());
        }
        let count = entry.threads as usize;
        if count > (len - size_of::<ProcessInfo>()) / size_of::<SYSTEM_THREAD_INFORMATION>() {
            return Err(invalid_table());
        }
        // SAFETY: The bounded array immediately follows the aligned header, has
        // the same alignment and contains only integers and opaque raw pointers.
        let threads =
            unsafe { slice::from_raw_parts(ptr.add(1).cast::<SYSTEM_THREAD_INFORMATION>(), count) };
        let image = if entry.image_len == 0 {
            &[]
        } else {
            let offset = entry
                .image_address
                .checked_sub(table.as_ptr().addr())
                .ok_or_else(invalid_table)?;
            let bytes = entry.image_len as usize;
            if offset < size_of::<ProcessInfo>() + size_of_val(threads)
                || offset > len
                || bytes > len - offset
                || !offset.is_multiple_of(2)
                || !bytes.is_multiple_of(2)
            {
                return Err(invalid_table());
            }
            // SAFETY: Use the validated offset into this record, not the returned pointer.
            // Both offset and length are even, and the record is at least u16-aligned.
            unsafe { slice::from_raw_parts(table.as_ptr().add(offset).cast::<u16>(), bytes / 2) }
        };
        visit(entry, image, threads);
        if next == 0 {
            return Ok(());
        }
        table = &table[next..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sampler::Frame;
    use std::time::Duration;

    #[test]
    fn rejects_image_crossing_into_another_record() {
        use std::mem::offset_of;

        let size = size_of::<ProcessInfo>();
        let mut words = [0u64; 2 * size_of::<ProcessInfo>() / 8];
        // SAFETY: words is initialized and exclusively borrowed for this byte view.
        let table = unsafe {
            slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), size_of_val(&words))
        };
        table[..4].copy_from_slice(&(size as u32).to_ne_bytes());
        let len = offset_of!(ProcessInfo, image_len);
        table[len..len + 2].copy_from_slice(&2u16.to_ne_bytes());
        let pointer = offset_of!(ProcessInfo, image_address);
        let address = table.as_ptr().addr() + size;
        table[pointer..pointer + size_of::<usize>()].copy_from_slice(&address.to_ne_bytes());
        let err = visit(table, |_, _, _| panic!("invalid record accepted")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_threads_crossing_into_another_record() {
        let mut words = [0u64; 2 * size_of::<ProcessInfo>() / 8];
        // SAFETY: words provides initialized aligned storage for the test records.
        let table = unsafe {
            slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), size_of_val(&words))
        };
        table[..4].copy_from_slice(&(size_of::<ProcessInfo>() as u32).to_ne_bytes());
        table[4..8].copy_from_slice(&1u32.to_ne_bytes());
        let err = visit(table, |_, _, _| panic!("invalid record accepted")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn pid_reuse_does_not_transfer_name_or_counters() {
        let mut entry = ProcessInfo {
            pid: 101,
            created: 1234,
            kernel: 20,
            user: 30,
            read: 500,
            write: 700,
            ..Default::default()
        };
        let mut first = Frame::default();
        let span = Duration::from_millis(500);
        first.process(&Frame::default(), &entry, &[65], span, None);
        entry.kernel += 20;
        entry.user += 30;
        entry.read += 110;
        entry.write = 0;
        let mut second = Frame::default();
        let same = second.process(&first, &entry, &[65], span, Some(200));
        assert_eq!(
            (same.cpu, same.read_bps, same.write_bps),
            (Some(25.0), Some(220), None)
        );
        entry.created += 1;
        let reused = second.process(&first, &entry, &[66], span, Some(200));
        assert_eq!(&*reused.name, "B");
        assert_eq!(
            (reused.cpu, reused.read_bps, reused.write_bps),
            (None, None, None)
        );
    }
}
