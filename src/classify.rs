mod inventory;
mod properties;

use crate::{
    highlight::Kind,
    model::{ProcessId, Snapshot},
    process::open,
};
use inventory::Inventory;
use properties::Identity;
use std::{
    collections::HashMap,
    io,
    os::windows::io::{AsRawHandle, OwnedHandle},
};
use windows_sys::Win32::System::Threading::PROCESS_QUERY_INFORMATION;

const REFRESH_MS: u64 = 2_000;
const QUERY_LIMIT: usize = 128;
const OTHER_CLASSES: u32 = Kind::Suspended.bit()
    | Kind::Partial.bit()
    | Kind::Started.bit()
    | Kind::Exited.bit()
    | Kind::Custom.bit();

#[derive(Default)]
struct Cached {
    identity: Option<Identity>,
    live: u32,
    inventory: u32,
    next_ms: u64,
    seen: bool,
}

fn query_handle(id: ProcessId) -> io::Result<OwnedHandle> {
    // CheckRemoteDebuggerPresent needs query access. Other properties still work
    // with a limited query handle when Windows restricts the broader request.
    match open(id, PROCESS_QUERY_INFORMATION) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => open(id, 0),
        result => result,
    }
}

impl Cached {
    fn refresh(&mut self, id: ProcessId, now: u64, own: Option<&[u8]>) {
        let Ok(handle) = query_handle(id) else {
            self.live = 0;
            self.next_ms = now + 15_000;
            return;
        };
        let raw = handle.as_raw_handle();
        self.identity
            .get_or_insert_with(|| Identity::query(raw, own));
        self.live = properties::live(raw);
        self.next_ms = now + REFRESH_MS;
    }
}

pub struct Classifier {
    own: Option<Vec<u8>>,
    cache: HashMap<ProcessId, Cached>,
    inventory: Inventory,
    inventory_ms: u64,
    cursor: usize,
}

impl Default for Classifier {
    fn default() -> Self {
        Self {
            own: properties::current_user(),
            cache: HashMap::new(),
            inventory: Inventory::default(),
            inventory_ms: 0,
            cursor: 0,
        }
    }
}

impl Classifier {
    pub fn sample(&mut self, s: &mut Snapshot) {
        let now = s.at_ms;
        let inventory = if now >= self.inventory_ms {
            self.inventory_ms = now + REFRESH_MS;
            Some(self.inventory.refresh())
        } else {
            None
        };
        let mut budget = QUERY_LIMIT;
        let start = self.cursor.min(s.processes.len());
        let (before, after) = s.processes.split_at(start);
        for (i, process) in after.iter().chain(before).enumerate() {
            let id = process.id;
            let entry = self.cache.entry(id).or_default();
            entry.seen = true;
            // Associate PID-only observations with this generation on the inventory tick only.
            if let Some(pids) = inventory {
                entry.inventory = pids.get(&id.pid).copied().unwrap_or_default();
            }
            if budget != 0 && now >= entry.next_ms {
                entry.refresh(id, now, self.own.as_deref());
                budget -= 1;
                if budget == 0 {
                    self.cursor = (start + i + 1) % s.processes.len();
                }
            }
            let activity = s.telemetry.activity.entry(id.pid).or_default();
            activity.classes = (activity.classes & OTHER_CLASSES) | entry.inventory | entry.live;
            if let Some(identity) = &entry.identity {
                activity.classes |= identity.classes;
                activity.app_id.clone_from(&identity.app_id);
            } else {
                activity.app_id = None;
            }
        }
        self.cache
            .retain(|_, entry| std::mem::take(&mut entry.seen));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sampler::Sampler;
    use std::sync::Arc;

    #[test]
    fn current_user_is_bound_to_creation_time_without_replacing_activity() {
        let pid = std::process::id();
        let mut s = Sampler::default().sample().unwrap();
        s.processes.retain(|p| p.id.pid == pid);
        let activity = s.telemetry.activity.entry(pid).or_default();
        activity.classes = Kind::Partial.bit();
        activity.gpu = Some(0.25);
        activity.user = Some(Arc::from("existing name"));
        let mut classifier = Classifier::default();
        classifier.sample(&mut s);
        let first = &s.telemetry.activity[&pid];
        assert_ne!(first.classes & Kind::Own.bit(), 0);
        assert_ne!(first.classes & Kind::Partial.bit(), 0);
        let old = s.processes[0].id;
        let cached = classifier.cache.get_mut(&old).unwrap();
        cached.inventory |= Kind::Service.bit();
        cached.identity.as_mut().unwrap().app_id = Some(Arc::from("package!app"));
        classifier.sample(&mut s);
        let before = &s.telemetry.activity[&pid];
        assert_eq!(before.app_id.as_deref(), Some("package!app"));
        assert_ne!(before.classes & Kind::Service.bit(), 0);
        s.processes[0].id.created += 1;
        classifier.sample(&mut s);
        let after = &s.telemetry.activity[&pid];
        assert_eq!(after.classes, Kind::Partial.bit());
        assert_eq!(after.app_id, None);
        assert_eq!(after.gpu, Some(0.25));
        assert_eq!(after.user.as_deref(), Some("existing name"));
    }
}
