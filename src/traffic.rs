mod etw;

use crate::model::Snapshot;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_PRIVILEGE_NOT_HELD};

#[derive(Default)]
pub struct Traffic {
    trace: Option<Result<etw::Trace, u32>>,
    retry_at: Option<Instant>,
    window: Window,
}

#[derive(Default)]
struct Window {
    current: Arc<Mutex<Table>>,
    previous: Table,
    last_ms: Option<u64>,
}

type Table = HashMap<u32, Counts>;

#[derive(Default)]
struct Counts {
    created: u64,
    rx: u64,
    tx: u64,
}

impl Traffic {
    pub fn sample(&mut self, s: &mut Snapshot) {
        if self.retry_at.is_some_and(|when| Instant::now() >= when) {
            self.trace = None;
            self.retry_at = None;
            self.window = Window::default();
        }
        let trace = self
            .trace
            .get_or_insert_with(|| etw::Trace::start(Arc::clone(&self.window.current)));
        let result = match trace {
            Ok(active) => active.flush(),
            Err(code) => Err(*code),
        };
        s.telemetry.network_status = match result {
            Ok(complete) => {
                self.window.finish(s, complete);
                (!complete).then(|| "Network events lost; skipping this interval".into())
            }
            Err(code) => {
                *trace = Err(code);
                for activity in s.telemetry.activity.values_mut() {
                    activity.rx_bps = None;
                    activity.tx_bps = None;
                }
                Some(match code {
                    ERROR_ACCESS_DENIED | ERROR_PRIVILEGE_NOT_HELD => {
                        "Process network: run as administrator or join Performance Log Users".into()
                    }
                    _ => {
                        self.retry_at
                            .get_or_insert_with(|| Instant::now() + Duration::from_secs(30));
                        format!("Process network trace unavailable (Windows error {code})")
                    }
                })
            }
        };
    }
}

impl Window {
    fn finish(&mut self, s: &mut Snapshot, complete: bool) {
        let elapsed = self
            .last_ms
            .replace(s.at_ms)
            .and_then(|t| s.at_ms.checked_sub(t));
        let rate = |bytes: u64| {
            (u128::from(bytes) * 1000)
                .checked_div(u128::from(elapsed?))?
                .try_into()
                .ok()
        };
        self.previous.clear();
        self.previous.extend(s.processes.iter().map(|p| {
            let counts = Counts {
                created: p.id.created,
                ..Default::default()
            };
            (p.id.pid, counts)
        }));
        std::mem::swap(
            &mut *self.current.lock().unwrap_or_else(|e| e.into_inner()),
            &mut self.previous,
        );
        for p in &s.processes {
            let activity = s.telemetry.activity.entry(p.id.pid).or_default();
            let counts = self
                .previous
                .get(&p.id.pid)
                .filter(|c| complete && c.created == p.id.created);
            activity.rx_bps = counts.and_then(|c| rate(c.rx));
            activity.tx_bps = counts.and_then(|c| rate(c.tx));
        }
    }
}

fn account(table: &Mutex<Table>, id: u16, time: u64, data: &[u8]) {
    // Kernel-Network v0 starts with the socket owner's PID and size, not the header PID.
    let receive = match id {
        10 | 26 | 42 | 58 => false,
        11 | 27 | 43 | 59 => true,
        _ => return,
    };
    let Some((pid, rest)) = data.split_first_chunk::<4>() else {
        return;
    };
    let Some(bytes) = rest.first_chunk::<4>() else {
        return;
    };
    let mut table = table.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(counts) = table.get_mut(&u32::from_le_bytes(*pid))
        && time >= counts.created
    {
        let total = if receive {
            &mut counts.rx
        } else {
            &mut counts.tx
        };
        *total = total.saturating_add(u64::from(u32::from_le_bytes(*bytes)));
    }
}

#[cfg(test)]
mod tests;
