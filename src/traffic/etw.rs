use super::{Table, account};
use std::{
    ptr::null,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_GEN_FAILURE, ERROR_WMI_INSTANCE_NOT_FOUND, GetLastError},
        System::{Com::CoCreateGuid, Diagnostics::Etw::*},
    },
    core::GUID,
};

const NETWORK: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);
const IPV4_AND_IPV6: u64 = 0x10 | 0x20;

pub(super) struct Trace {
    control: CONTROLTRACE_HANDLE,
    guid: GUID,
    reader: Option<PROCESSTRACE_HANDLE>,
    worker: Option<JoinHandle<u32>>,
    lost: (u32, u32),
}

#[repr(C)]
struct Properties {
    header: EVENT_TRACE_PROPERTIES,
    name: [u16; 64],
}

impl Properties {
    fn new(guid: GUID) -> Self {
        Self {
            header: EVENT_TRACE_PROPERTIES {
                Wnode: WNODE_HEADER {
                    BufferSize: size_of::<Self>() as u32,
                    Guid: guid,
                    Flags: WNODE_FLAG_TRACED_GUID,
                    ..Default::default()
                },
                LoggerNameOffset: std::mem::offset_of!(Self, name) as u32,
                ..Default::default()
            },
            name: [0; 64],
        }
    }
}

fn name(guid: GUID) -> Vec<u16> {
    format!(
        "Taskline Network {:08x}{:04x}{:04x}{:016x}\0",
        guid.data1,
        guid.data2,
        guid.data3,
        u64::from_be_bytes(guid.data4)
    )
    .encode_utf16()
    .collect()
}

impl Trace {
    pub(super) fn start(table: Arc<Mutex<Table>>) -> Result<Self, u32> {
        let mut guid = GUID::default();
        // SAFETY: The output GUID is writable for the duration of the call.
        let hr = unsafe { CoCreateGuid(&mut guid) };
        if hr < 0 {
            return Err(hr as u32);
        }
        let mut name = name(guid);
        let mut properties = Properties::new(guid);
        properties.header.Wnode.ClientContext = 2; // FILETIME, like process creation times.
        properties.header.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        properties.header.FlushTimer = 1;
        let mut control = CONTROLTRACE_HANDLE::default();
        // SAFETY: The NUL-terminated name fits the trailing storage in the properties buffer.
        let code =
            unsafe { StartTraceW(&mut control, name.as_ptr(), (&raw mut properties).cast()) };
        if code != 0 {
            return Err(code);
        }
        let mut trace = Self {
            control,
            guid,
            reader: None,
            worker: None,
            lost: (0, 0),
        };
        let mut log = EVENT_TRACE_LOGFILEW {
            LoggerName: name.as_mut_ptr(),
            Anonymous1: EVENT_TRACE_LOGFILEW_0 {
                ProcessTraceMode: PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_REAL_TIME,
            },
            Anonymous2: EVENT_TRACE_LOGFILEW_1 {
                EventRecordCallback: Some(event),
            },
            Context: Arc::as_ptr(&table).cast_mut().cast(),
            ..Default::default()
        };
        // SAFETY: The callback matches the mode; the Arc lives through ProcessTrace.
        let reader = unsafe { OpenTraceW(&mut log) };
        if reader.Value == usize::MAX as u64 {
            // SAFETY: OpenTraceW just failed on this thread.
            return Err(unsafe { GetLastError() });
        }
        trace.reader = Some(reader);
        // SAFETY: Only this newly created session subscribes to the manifest provider.
        let code = unsafe {
            EnableTraceEx2(
                control,
                &NETWORK,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                TRACE_LEVEL_INFORMATION as u8,
                IPV4_AND_IPV6,
                0,
                1000,
                null(),
            )
        };
        if code != 0 {
            return Err(code);
        }
        let worker = thread::Builder::new()
            .name("Network accounting".into())
            .spawn(move || {
                // SAFETY: One live real-time reader, with its context retained until return.
                let status = unsafe { ProcessTrace(&reader, 1, null(), null()) };
                drop((table, name));
                status
            })
            .map_err(|e| {
                e.raw_os_error()
                    .map_or(ERROR_GEN_FAILURE, |code| code as u32)
            })?;
        trace.worker = Some(worker);
        Ok(trace)
    }

    fn control(&self, action: EVENT_TRACE_CONTROL) -> Result<(u32, u32), u32> {
        let mut properties = Properties::new(self.guid);
        // SAFETY: Address the owned session only by its handle, with a full output buffer.
        let code =
            unsafe { ControlTraceW(self.control, null(), (&raw mut properties).cast(), action) };
        if code != 0 {
            return Err(code);
        }
        Ok((
            properties.header.EventsLost,
            properties.header.RealTimeBuffersLost,
        ))
    }

    pub(super) fn flush(&mut self) -> Result<bool, u32> {
        if let Some(worker) = self.worker.take_if(|w| w.is_finished()) {
            return Err(match worker.join() {
                Ok(0) => ERROR_WMI_INSTANCE_NOT_FOUND,
                Ok(code) => code,
                Err(_) => ERROR_GEN_FAILURE,
            });
        }
        let lost = self.control(EVENT_TRACE_CONTROL_FLUSH)?;
        Ok(std::mem::replace(&mut self.lost, lost) == lost)
    }
}

impl Drop for Trace {
    fn drop(&mut self) {
        let _ = self.control(EVENT_TRACE_CONTROL_STOP);
        if let Some(reader) = self.reader.take() {
            // SAFETY: CloseTrace allows cancellation while processing a real-time session.
            unsafe { CloseTrace(reader) };
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

unsafe extern "system" fn event(record: *mut EVENT_RECORD) {
    // SAFETY: ProcessTrace borrows this record to our callback for this call only.
    let record = unsafe { &*record };
    let header = &record.EventHeader;
    let provider = header.ProviderId;
    if provider.data1 != NETWORK.data1
        || provider.data2 != NETWORK.data2
        || provider.data3 != NETWORK.data3
        || provider.data4 != NETWORK.data4
        || header.EventDescriptor.Version != 0
        || record.UserData.is_null()
    {
        return;
    }
    let len = usize::from(record.UserDataLength.min(8));
    // SAFETY: Context points into the worker's Arc; the prefix fits the event payload.
    let (table, prefix) = unsafe {
        (
            &*record.UserContext.cast::<Mutex<Table>>(),
            std::slice::from_raw_parts(record.UserData.cast::<u8>(), len),
        )
    };
    let id = header.EventDescriptor.Id;
    account(table, id, header.TimeStamp as u64, prefix);
}

#[test]
fn event_uses_the_payload_owner_only_for_the_expected_schema() {
    let table = Mutex::new(Table::from([(77, super::Counts::default())]));
    let mut data = [77u8, 0, 0, 0, 0, 2, 0, 0];
    let mut record = EVENT_RECORD {
        UserContext: (&raw const table).cast_mut().cast(),
        UserData: data.as_mut_ptr().cast(),
        ..Default::default()
    };
    record.EventHeader.ProcessId = 4;
    record.EventHeader.EventDescriptor.Id = 59;
    for (provider, version, length) in [
        (GUID::default(), 0, 8),
        (NETWORK, 1, 8),
        (NETWORK, 0, 7),
        (NETWORK, 0, 8),
    ] {
        record.EventHeader.ProviderId = provider;
        record.EventHeader.EventDescriptor.Version = version;
        record.UserDataLength = length;
        // SAFETY: Both the mutex and the eight-byte prefix outlive each callback.
        unsafe { event(&mut record) };
    }
    let table = table.into_inner().unwrap();
    assert_eq!(table[&77].rx, 512);
    assert_eq!(table[&77].tx, 0);
}

#[cfg(test)]
pub(super) fn assert_stopped(trace: Trace) {
    let logger = name(trace.guid);
    let mut properties = Properties::new(trace.guid);
    drop(trace);
    // SAFETY: Query only our unique NUL-terminated name, into a full output buffer.
    let status = unsafe {
        ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            logger.as_ptr(),
            (&raw mut properties).cast(),
            EVENT_TRACE_CONTROL_QUERY,
        )
    };
    assert_eq!(status, ERROR_WMI_INSTANCE_NOT_FOUND);
}
