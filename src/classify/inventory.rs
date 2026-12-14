use crate::highlight::Kind;
use std::{collections::HashMap, mem::size_of_val, ptr::null, slice};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS, GetLastError},
        System::{Diagnostics::Etw::*, Services::*},
    },
    core::GUID,
};

#[derive(Default)]
pub(super) struct Inventory {
    page: Vec<u64>,
    pids: HashMap<u32, u32>,
}

impl Inventory {
    pub(super) fn refresh(&mut self) -> &HashMap<u32, u32> {
        self.pids.clear();
        self.page.resize(256 * 1024 / size_of::<u64>(), 0);
        self.services();
        self.managed();
        &self.pids
    }

    fn services(&mut self) {
        // SAFETY: Null names select the local, active SCM database. Only enumerate access is requested.
        let manager = unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_ENUMERATE_SERVICE) };
        if manager.is_null() {
            return;
        }
        let mut resume = 0;
        loop {
            let mut count = 0;
            // SAFETY: The aligned page has the advertised writable size and the resume
            // handle is shared only between successive calls on this manager.
            let done = unsafe {
                EnumServicesStatusExW(
                    manager,
                    SC_ENUM_PROCESS_INFO,
                    SERVICE_WIN32,
                    SERVICE_ACTIVE,
                    self.page.as_mut_ptr().cast(),
                    size_of_val(self.page.as_slice()) as u32,
                    &mut 0,
                    &mut count,
                    &mut resume,
                    null(),
                )
            } != 0;
            // SAFETY: GetLastError reads this thread's last call status.
            if !done && (count == 0 || unsafe { GetLastError() } != ERROR_MORE_DATA) {
                break;
            }
            // SAFETY: Success and ERROR_MORE_DATA both return count complete records in the page.
            let records = unsafe {
                slice::from_raw_parts(
                    self.page.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(),
                    count as usize,
                )
            };
            for record in records {
                let status = &record.ServiceStatusProcess;
                // SCM doesn't guarantee a valid PID while starting or stopping.
                if status.dwProcessId != 0
                    && matches!(
                        status.dwCurrentState,
                        SERVICE_RUNNING
                            | SERVICE_PAUSED
                            | SERVICE_PAUSE_PENDING
                            | SERVICE_CONTINUE_PENDING
                    )
                {
                    *self.pids.entry(status.dwProcessId).or_default() |= Kind::Service.bit();
                }
            }
            if done {
                break;
            }
        }
        // SAFETY: This is the only close of a successfully opened SCM handle.
        unsafe { CloseServiceHandle(manager) };
    }

    fn managed(&mut self) {
        // Microsoft-Windows-DotNETRuntime registrations, not an event session.
        let clr = GUID::from_u128(0xe13c0d23_ccbc_4e12_931b_d9cc2eee27e4);
        let mut bytes = 0;
        // SAFETY: The class takes a single GUID, a writable aligned page and its byte length.
        let result = unsafe {
            EnumerateTraceGuidsEx(
                TraceGuidQueryInfo,
                (&raw const clr).cast(),
                size_of::<GUID>() as u32,
                self.page.as_mut_ptr().cast(),
                size_of_val(self.page.as_slice()) as u32,
                &mut bytes,
            )
        };
        if result == ERROR_SUCCESS {
            // SAFETY: On success bytes is the used size. The aligned page holds complete ULONGs.
            let words = unsafe {
                slice::from_raw_parts(self.page.as_ptr().cast::<u32>(), bytes as usize / 4)
            };
            registered(words, |pid| {
                *self.pids.entry(pid).or_default() |= Kind::Managed.bit();
            });
        }
    }
}

fn registered(words: &[u32], mut visit: impl FnMut(u32)) {
    // TRACE_GUID_INFO, then TRACE_PROVIDER_INSTANCE_INFO interleaved with enable records.
    let &[count, _, ref records @ ..] = words else {
        return;
    };
    let mut remaining = records;
    for _ in 0..count {
        let &[next, _, pid, flags, ..] = remaining else {
            break;
        };
        if pid != 0 && flags & TRACE_PROVIDER_FLAG_PRE_ENABLE == 0 {
            visit(pid);
        }
        if next < size_of::<TRACE_PROVIDER_INSTANCE_INFO>() as u32 || !next.is_multiple_of(4) {
            break;
        }
        let Some(rest) = remaining.get(next as usize / 4..) else {
            break;
        };
        remaining = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_pre_enabled_providers_and_skips_enable_records() {
        let mut pids = Vec::new();
        let words = [
            3,
            0,
            48,
            1,
            123,
            0,
            0,
            0,
            456,
            0,
            0,
            0,
            0,
            0,
            16,
            0,
            789,
            TRACE_PROVIDER_FLAG_PRE_ENABLE,
            0,
            0,
            987,
            0,
        ];
        registered(&words, |pid| pids.push(pid));
        assert_eq!(pids, [123, 987]);
        pids.clear();
        registered(&words[..words.len() - 1], |pid| pids.push(pid));
        assert_eq!(pids, [123]);
    }
}
