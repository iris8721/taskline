use std::{collections::HashMap, slice, sync::Arc, time::Instant};

use windows_sys::Win32::NetworkManagement::{
    IpHelper::{FreeMibTable, GetIfTable2, IF_TYPE_SOFTWARE_LOOPBACK, MIB_IF_ROW2, MIB_IF_TABLE2},
    Ndis::{IfOperStatusUp, NET_IF_ACCESS_LOOPBACK, NdisMediumLoopback},
};

use crate::telemetry::Adapter;

struct Table(*mut MIB_IF_TABLE2);

impl Drop for Table {
    fn drop(&mut self) {
        // SAFETY: Only a successful GetIfTable2 result is owned here.
        unsafe { FreeMibTable(self.0.cast()) };
    }
}

struct Link {
    at: Instant,
    name: Arc<str>,
    description: Arc<str>,
    up: bool,
    rx: u64,
    tx: u64,
}

#[derive(Default)]
pub(super) struct Adapters(HashMap<u64, Link>);

impl Adapters {
    pub(super) fn sample(&mut self, out: &mut Vec<Adapter>) {
        out.clear();
        let mut table = std::ptr::null_mut();
        // SAFETY: The pointer receives a new IP Helper allocation on success.
        if unsafe { GetIfTable2(&mut table) } != 0 {
            return;
        }
        let table = Table(table);
        // SAFETY: The trailing array has NumEntries rows and is live until table drops.
        let rows = unsafe {
            slice::from_raw_parts(
                (&raw const (*table.0).Table).cast::<MIB_IF_ROW2>(),
                (*table.0).NumEntries as usize,
            )
        };
        self.update(rows, Instant::now(), out);
    }

    fn update(&mut self, rows: &[MIB_IF_ROW2], now: Instant, out: &mut Vec<Adapter>) {
        out.reserve(self.0.len());
        for row in rows {
            // Filter modules and endpoint interfaces can mirror another adapter's traffic.
            if row.Type == IF_TYPE_SOFTWARE_LOOPBACK
                || row.MediaType == NdisMediumLoopback
                || row.AccessType == NET_IF_ACCESS_LOOPBACK
                || row.InterfaceAndOperStatusFlags._bitfield & 0x82 != 0
            {
                continue;
            }
            // SAFETY: Value is the integer view of the NET_LUID union.
            let id = unsafe { row.InterfaceLuid.Value };
            let old = self.0.get(&id);
            let up = row.OperStatus == IfOperStatusUp;
            let rate = |bytes: u64, previous: fn(&Link) -> u64| {
                let old = old.filter(|link| up && link.up)?;
                let elapsed = now.duration_since(old.at).as_nanos();
                let delta = u128::from(bytes.checked_sub(previous(old))?);
                (delta * 1_000_000_000)
                    .checked_div(elapsed)?
                    .try_into()
                    .ok()
            };
            let name = label(&row.Alias, old.map(|l| &l.name));
            let description = label(&row.Description, old.map(|l| &l.description));
            let link_bps = [row.ReceiveLinkSpeed, row.TransmitLinkSpeed]
                .into_iter()
                .filter(|&speed| speed != u64::MAX)
                .max()
                .unwrap_or(0)
                / 8;
            out.push(Adapter {
                id,
                name: Arc::clone(&name),
                description: Arc::clone(&description),
                link_bps,
                up,
                rx_bps: rate(row.InOctets, |l| l.rx),
                tx_bps: rate(row.OutOctets, |l| l.tx),
                errors: row.InErrors.saturating_add(row.OutErrors),
                discarded: row.InDiscards.saturating_add(row.OutDiscards),
            });
            self.0.insert(
                id,
                Link {
                    at: now,
                    name,
                    description,
                    up,
                    rx: row.InOctets,
                    tx: row.OutOctets,
                },
            );
        }
        self.0.retain(|_, link| link.at == now);
        out.sort_unstable_by_key(|a| (!a.up, a.id));
    }
}

fn label(text: &[u16], previous: Option<&Arc<str>>) -> Arc<str> {
    let text = super::wide(text);
    match previous {
        Some(old) if old.encode_utf16().eq(text.iter().copied()) => Arc::clone(old),
        _ => String::from_utf16_lossy(text).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn reset_and_reconnection_require_fresh_baselines() {
        let start = Instant::now();
        let mut links = Adapters::default();
        let mut sample = |ms, up, rx, tx| {
            let row = MIB_IF_ROW2 {
                OperStatus: if up { IfOperStatusUp } else { 2 },
                InOctets: rx,
                OutOctets: tx,
                ReceiveLinkSpeed: u64::MAX,
                TransmitLinkSpeed: 80_000,
                ..Default::default()
            };
            let mut out = Vec::new();
            let loopback = MIB_IF_ROW2 {
                Type: IF_TYPE_SOFTWARE_LOOPBACK,
                ..row
            };
            links.update(
                &[row, loopback],
                start + Duration::from_millis(ms),
                &mut out,
            );
            assert_eq!(out.len(), 1);
            let adapter = &out[0];
            assert_eq!(adapter.link_bps, 10_000);
            (adapter.rx_bps, adapter.tx_bps)
        };
        assert_eq!(sample(0, true, 100, 10), (None, None));
        assert_eq!(sample(500, true, 150, 1), (Some(100), None));
        assert_eq!(sample(900, false, 170, 10), (None, None));
        assert_eq!(sample(1000, true, 250, 20), (None, None));
        assert_eq!(sample(2000, true, 250, 30), (Some(0), Some(10)));
    }
}
