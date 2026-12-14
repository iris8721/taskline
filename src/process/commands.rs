use super::{User, open};
use crate::model::{ProcessId, Snapshot};
use std::{
    collections::HashMap,
    fmt::Write,
    os::windows::io::AsRawHandle,
    sync::{
        Arc,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::System::{
        Com::*,
        Rpc::{RPC_C_AUTHN_WINNT, RPC_C_AUTHZ_NONE},
        Wmi::*,
    },
    core::{BSTR, Interface, PCWSTR, Result, w},
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

struct Row {
    id: ProcessId,
    text: Option<Arc<str>>,
}

type Batch = HashMap<u32, Row>;

struct Pending {
    results: Receiver<Batch>,
    discard: bool,
}

#[derive(Default)]
pub(super) struct Commands {
    cache: Option<Batch>,
    pending: Option<Pending>,
    last: Option<Instant>,
}

impl Commands {
    pub(super) fn set_enabled(&mut self, enabled: bool) {
        if enabled {
            self.cache.get_or_insert_with(Batch::new);
        } else {
            self.cache = None;
            self.last = None;
            // Keep the worker slot occupied until the outstanding WMI call finishes.
            if let Some(pending) = &mut self.pending {
                pending.discard = true;
            }
        }
    }

    fn collect(&mut self) {
        let Some(pending) = &self.pending else { return };
        match pending.results.try_recv() {
            Ok(batch) => {
                if !pending.discard
                    && let Some(cache) = &mut self.cache
                {
                    cache.extend(batch);
                }
            }
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {}
        }
        self.pending = None;
    }

    pub(super) fn sample(&mut self, s: &mut Snapshot) {
        self.collect();
        let Some(cache) = &mut self.cache else { return };
        let ready = self.pending.is_none()
            && self
                .last
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
        let mut batch = Batch::new();
        for process in &s.processes {
            let id = process.id;
            let Some(activity) = s.telemetry.activity.get_mut(&id.pid) else {
                continue;
            };
            if let Some(row) = cache.get(&id.pid) {
                if row.id == id {
                    activity.command = row.text.clone();
                    continue;
                }
                cache.remove(&id.pid);
            }
            if ready && activity.path.is_some() && batch.len() < 512 {
                batch.insert(id.pid, Row { id, text: None });
            }
        }
        cache.retain(|pid, _| s.telemetry.activity.contains_key(pid));
        if batch.is_empty() {
            return;
        }
        self.last = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        if thread::Builder::new()
            .name("Taskline command search".into())
            .spawn(move || {
                query(&mut batch);
                let _ = tx.send(batch);
            })
            .is_ok()
        {
            self.pending = Some(Pending {
                results: rx,
                discard: false,
            });
        }
    }
}

fn query(batch: &mut Batch) {
    let mut user = User::new();
    // SAFETY: The pseudo-handle is valid for this process and must not be closed.
    let Ok(me) = user.read(unsafe { GetCurrentProcess() }) else {
        batch.clear();
        return;
    };
    let ids: Vec<_> = batch
        .values()
        .filter_map(|row| {
            let process = open(row.id, 0).ok()?;
            (User::new().read(process.as_raw_handle()).ok()? == me).then_some(row.id.pid)
        })
        .collect();
    if ids.is_empty() {
        return;
    }
    // SAFETY: This private worker drops all COM interfaces before leaving the apartment.
    let complete = unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() {
            let result = fetch(&ids, batch);
            CoUninitialize();
            matches!(result, Ok(true))
        } else {
            false
        }
    };
    // A failed or timed-out query is not evidence that the process has no command line.
    if !complete {
        for pid in ids {
            if batch[&pid].text.is_none() {
                batch.remove(&pid);
            }
        }
    }
}

fn fetch(ids: &[u32], batch: &mut Batch) -> Result<bool> {
    let empty = BSTR::new();
    // SAFETY: All interfaces stay in this worker's apartment. Query only the local
    // namespace as the current account, with bounded WQL expressions and waits.
    unsafe {
        let locator: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER)?;
        let services = locator.ConnectServer(
            &BSTR::from("ROOT\\CIMV2"),
            &empty,
            &empty,
            &empty,
            WBEM_FLAG_CONNECT_USE_MAX_WAIT.0,
            &empty,
            None,
        )?;
        CoSetProxyBlanket(
            &services,
            RPC_C_AUTHN_WINNT,
            RPC_C_AUTHZ_NONE,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )?;
        let language = BSTR::from("WQL");
        let mut buffer = vec![0u16; 32768];
        let mut sql = String::new();
        for chunk in ids.chunks(64) {
            sql.clear();
            sql.push_str("SELECT ProcessId, CommandLine FROM Win32_Process WHERE ");
            for (index, pid) in chunk.iter().enumerate() {
                if index != 0 {
                    sql.push_str(" OR ");
                }
                let _ = write!(sql, "ProcessId={pid}");
            }
            let rows = services.ExecQuery(
                &language,
                &BSTR::from(sql.as_str()),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )?;
            loop {
                let mut items = [None];
                let mut count = 0;
                let status = rows.Next(1000, &mut items, &mut count);
                status.ok()?;
                if status.0 == WBEM_S_TIMEDOUT.0 {
                    return Ok(false);
                }
                let Some(item) = items[0].take() else { break };
                let object: IWbemObjectAccess = item.cast()?;
                let _ = record(&object, batch, &mut buffer);
            }
        }
    }
    Ok(true)
}

fn record(object: &IWbemObjectAccess, batch: &mut Batch, buffer: &mut [u16]) -> Result<()> {
    let (mut kind, mut handle, mut length) = (0, 0, 0);
    // SAFETY: The Win32_Process schema supplies a DWORD PID and UTF-16 CommandLine.
    // ReadPropertyValue counts bytes; the backing slice stays aligned and writable.
    unsafe {
        object.GetPropertyHandle(w!("ProcessId"), &mut kind, &mut handle)?;
        let Some(row) = batch.get_mut(&object.ReadDWORD(handle)?) else {
            return Ok(());
        };
        object.GetPropertyHandle(w!("CommandLine"), &mut kind, &mut handle)?;
        let bytes = std::slice::from_raw_parts_mut(buffer.as_mut_ptr().cast(), size_of_val(buffer));
        object.ReadPropertyValue(handle, &mut length, bytes)?;
        // WMI keys by PID only. Recheck the full identity after reading its row.
        if length > 2
            && length % 2 == 0
            && let Some(text) = buffer
                .get(..length as usize / 2)
                .and_then(|s| s.strip_suffix(&[0]))
            && open(row.id, 0).is_ok()
        {
            row.text = String::from_utf16(text).ok().map(Arc::from);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reenabled_search_discards_results_from_the_previous_session() {
        let mut commands = Commands::default();
        commands.set_enabled(true);
        let (tx, results) = mpsc::channel();
        commands.pending = Some(Pending {
            results,
            discard: false,
        });
        commands.set_enabled(false);
        commands.set_enabled(true);
        commands.collect();
        let id = ProcessId {
            pid: 17,
            created: 42,
        };
        tx.send(Batch::from([(
            id.pid,
            Row {
                id,
                text: Some(Arc::from("old")),
            },
        )]))
        .unwrap();
        commands.collect();
        assert!(commands.cache.as_ref().unwrap().is_empty());
        assert!(commands.pending.is_none());
    }
}
