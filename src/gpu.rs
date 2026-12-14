mod memory;
mod pdh;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};

use crate::model::{ProcessId, Snapshot};
use crate::telemetry::Gpu;
use pdh::{Counter, Query};

#[derive(Default)]
pub struct Graphics {
    factory: Option<IDXGIFactory1>,
    adapters: Vec<Gpu>,
    query: Option<Query>,
    retry: Option<Instant>,
    stats: Stats,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Device {
    luid: u64,
    physical: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Engine {
    device: Device,
    index: u32,
}

#[derive(Clone, Copy)]
struct Timer {
    busy: u64,
    elapsed: u64,
}

struct Owner {
    id: ProcessId,
    usage: Option<f32>,
    memory: Option<memory::Memory>,
}

#[derive(Default)]
struct Stats {
    owners: HashMap<u32, Owner>,
    previous: HashMap<(ProcessId, Engine), Timer>,
    next: HashMap<(ProcessId, Engine), Timer>,
    engines: HashMap<Engine, (String, f32)>,
    memory: memory::Counters,
}

impl Graphics {
    pub fn sample(&mut self, s: &mut Snapshot) {
        let retry = self.retry.is_some_and(|at| Instant::now() >= at);
        // SAFETY: IsCurrent only checks the live factory's adapter list.
        let changed = self
            .factory
            .as_ref()
            .is_some_and(|f| !unsafe { f.IsCurrent() }.as_bool());
        if changed || retry || (self.query.is_none() && self.retry.is_none()) {
            if changed || self.factory.is_none() {
                self.discover();
            }
            self.query = Query::open();
            self.retry = None;
        }
        s.telemetry.gpus.clone_from(&self.adapters);
        for activity in s.telemetry.activity.values_mut() {
            activity.gpu = None;
            activity.gpu_dedicated = Default::default();
            activity.gpu_shared = Default::default();
        }
        let status = if let Some(query) = &mut self.query
            && query.collect()
        {
            let hardware = self.factory.as_ref().map(|_| self.adapters.as_slice());
            self.stats.update(query, s, hardware)
        } else {
            self.stats.previous.clear();
            Some("GPU counters unavailable")
        };
        let status = if s.telemetry.gpus.is_empty() {
            Some("No GPU detected")
        } else {
            status
        };
        if status.is_some() || self.factory.is_none() {
            self.retry
                .get_or_insert_with(|| Instant::now() + Duration::from_secs(30));
        } else {
            self.retry = None;
        }
        s.telemetry.gpu_status = status.map(String::from);
    }

    fn discover(&mut self) {
        self.adapters.clear();
        // SAFETY: The binding requests IDXGIFactory1 and owns the resulting COM reference.
        self.factory = unsafe { CreateDXGIFactory1() }.ok();
        let Some(factory) = &self.factory else { return };
        for index in 0.. {
            // SAFETY: The factory is live and the binding owns the returned adapter.
            let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
                break;
            };
            // SAFETY: The adapter lives through the descriptor call.
            let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
                continue;
            };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let name = desc.Description.split(|&ch| ch == 0).next().unwrap();
            self.adapters.push(Gpu {
                id: luid(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart),
                name: Arc::from(String::from_utf16_lossy(name)),
                capacity: Some(
                    desc.DedicatedVideoMemory as u64 + desc.DedicatedSystemMemory as u64,
                ),
                shared_limit: Some(desc.SharedSystemMemory as u64),
                ..Gpu::default()
            });
        }
    }
}

impl Stats {
    fn update(
        &mut self,
        query: &mut Query,
        s: &mut Snapshot,
        hardware: Option<&[Gpu]>,
    ) -> Option<&'static str> {
        self.owners.clear();
        for p in &s.processes {
            self.owners.insert(
                p.id.pid,
                Owner {
                    id: p.id,
                    usage: None,
                    memory: None,
                },
            );
        }
        let gpus = &mut s.telemetry.gpus;
        let engines = query.read(Counter::Engine, |name, busy, elapsed| {
            self.engine(name, Timer { busy, elapsed }, hardware);
        });
        self.finish_engines(gpus);
        let (adapter_memory, process_memory) =
            self.memory.sample(query, hardware, gpus, &mut self.owners);
        for (&pid, owner) in &self.owners {
            if owner.usage.is_some() || owner.memory.is_some() {
                let activity = s.telemetry.activity.entry(pid).or_default();
                activity.gpu = owner.usage;
                if let Some(memory) = &owner.memory {
                    activity.gpu_dedicated = memory.dedicated;
                    activity.gpu_shared = memory.shared;
                }
            }
        }
        match (engines, adapter_memory, process_memory) {
            (false, false, false) => Some("GPU counters unavailable"),
            (false, _, _) => Some("GPU engine counters unavailable"),
            (_, false, _) => Some("GPU memory counters unavailable"),
            (_, _, false) => Some("GPU process memory unavailable"),
            _ => None,
        }
    }

    fn engine(&mut self, name: &str, timer: Timer, hardware: Option<&[Gpu]>) {
        let Some((pid, device, rest)) = process(name, hardware) else {
            return;
        };
        let Some((index, kind)) = rest
            .strip_prefix("eng_")
            .and_then(|s| s.split_once("_engtype_"))
        else {
            return;
        };
        let Ok(index) = index.parse() else { return };
        let owner = self.owners.get_mut(&pid);
        let id = owner
            .as_deref()
            .map_or(ProcessId { pid, created: 0 }, |o| o.id);
        let engine = Engine { device, index };
        let key = (id, engine);
        self.next.insert(key, timer);
        let Some(usage) = self.previous.get(&key).and_then(|&old| timer.percent(old)) else {
            return;
        };
        if let Some(owner) = owner {
            peak(&mut owner.usage, usage);
        }
        let (_, total) = self.engines.entry(engine).or_insert_with(|| {
            let label = if device.physical == 0 {
                format!("{kind} ({index})")
            } else {
                format!("{kind} ({}:{index})", device.physical)
            };
            (label, 0.0)
        });
        *total = (*total + usage).min(100.0);
    }

    fn finish_engines(&mut self, gpus: &mut Vec<Gpu>) {
        std::mem::swap(&mut self.previous, &mut self.next);
        self.next.clear();
        for (engine, (name, usage)) in self.engines.drain() {
            let gpu = gpu(gpus, engine.device.luid);
            peak(&mut gpu.usage, usage);
            gpu.engines.insert(name, usage);
        }
    }
}

impl Timer {
    fn percent(self, old: Self) -> Option<f32> {
        let busy = self.busy.checked_sub(old.busy)?;
        let elapsed = self.elapsed.checked_sub(old.elapsed)?;
        (elapsed != 0).then(|| (100.0 * busy as f64 / elapsed as f64).min(100.0) as f32)
    }
}

fn gpu(gpus: &mut Vec<Gpu>, id: u64) -> &mut Gpu {
    if let Some(index) = gpus.iter().position(|gpu| gpu.id == id) {
        return &mut gpus[index];
    }
    gpus.push(Gpu {
        id,
        name: Arc::from(format!("GPU {id:016X}")),
        ..Gpu::default()
    });
    gpus.last_mut().unwrap()
}

fn add(total: &mut Option<u64>, bytes: u64) {
    *total = Some(total.unwrap_or_default().saturating_add(bytes));
}

fn peak(max: &mut Option<f32>, value: f32) {
    *max = Some(max.unwrap_or_default().max(value));
}

fn process<'a>(name: &'a str, hardware: Option<&[Gpu]>) -> Option<(u32, Device, &'a str)> {
    let (pid, rest) = name.strip_prefix("pid_")?.split_once('_')?;
    let (device, rest) = device(rest, hardware)?;
    Some((pid.parse().ok()?, device, rest))
}

fn device<'a>(name: &'a str, hardware: Option<&[Gpu]>) -> Option<(Device, &'a str)> {
    let (high, rest) = name.strip_prefix("luid_0x")?.split_once("_0x")?;
    let (low, rest) = rest.split_once("_phys_")?;
    let (physical, rest) = rest.split_once('_').unwrap_or((rest, ""));
    let high = u32::from_str_radix(high, 16).ok()?;
    let low = u32::from_str_radix(low, 16).ok()?;
    let luid = luid(high, low);
    if hardware.is_some_and(|cards| !cards.iter().any(|gpu| gpu.id == luid)) {
        return None;
    }
    Some((
        Device {
            luid,
            physical: physical.parse().ok()?,
        },
        rest,
    ))
}

fn luid(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREE_D: &str = "pid_4_luid_0x00000000_0x000123ab_phys_0_eng_0_engtype_3D";
    const COPY: &str = "pid_4_luid_0x00000000_0x000123ab_phys_0_eng_1_engtype_Copy";
    const OTHER: &str = "pid_8_luid_0x00000000_0x000123ab_phys_0_eng_0_engtype_3D";

    #[test]
    fn instance_preserves_signed_luid_bits_and_physical_index() {
        let name = "pid_504_luid_0xffffffff_0x012abCde_phys_12";
        let (pid, adapter, suffix) = process(name, None).unwrap();
        assert_eq!(
            (pid, adapter.luid, adapter.physical, suffix),
            (504, 0xffff_ffff_012a_bcde, 12, "")
        );
        let hardware = [Gpu {
            id: adapter.luid,
            ..Gpu::default()
        }];
        assert!(process(name, Some(&hardware)).is_some());
        assert!(process(THREE_D, Some(&hardware)).is_none());
        assert!(process("pid_504_luid_0x0_0x100000000_phys_0", None).is_none());
        assert!(process("pid_4_luid_0x0000_0x1_eng_0_engtype_Copy", None).is_none());
        assert!(process("_Total", None).is_none());
    }

    #[test]
    fn timer_distinguishes_idle_from_discontinuity() {
        let old = Timer {
            busy: 75,
            elapsed: 100,
        };
        assert_eq!(
            Timer {
                busy: 75,
                elapsed: 120
            }
            .percent(old),
            Some(0.0)
        );
        assert_eq!(
            Timer {
                busy: 76,
                elapsed: 120
            }
            .percent(old),
            Some(5.0)
        );
        assert_eq!(
            Timer {
                busy: 96,
                elapsed: 120
            }
            .percent(old),
            Some(100.0)
        );
        assert_eq!(
            Timer {
                busy: 74,
                elapsed: 120
            }
            .percent(old),
            None
        );
        assert_eq!(old.percent(old), None);
    }

    #[test]
    fn busiest_engine_combines_processes_but_never_reused_pids() {
        let mut stats = Stats::default();
        let mut gpus = Vec::new();
        let owner = |created| Owner {
            id: ProcessId { pid: 4, created },
            usage: None,
            memory: None,
        };
        stats.owners.insert(4, owner(1));
        for name in [THREE_D, COPY, OTHER] {
            stats.engine(
                name,
                Timer {
                    busy: 5,
                    elapsed: 100,
                },
                None,
            );
        }
        stats.finish_engines(&mut gpus);
        assert!(gpus.is_empty());
        for (name, busy) in [(THREE_D, 35), (COPY, 50), (OTHER, 30)] {
            stats.engine(name, Timer { busy, elapsed: 200 }, None);
        }
        stats.finish_engines(&mut gpus);
        assert_eq!(stats.owners[&4].usage, Some(45.0));
        assert_eq!(gpus[0].usage, Some(55.0));
        assert_eq!(gpus[0].engines["Copy (1)"], 45.0);
        stats.owners.insert(4, owner(2));
        stats.engine(
            THREE_D,
            Timer {
                busy: 40,
                elapsed: 300,
            },
            None,
        );
        assert_eq!(stats.owners[&4].usage, None);
        stats.finish_engines(&mut gpus);
        stats.finish_engines(&mut gpus);
        stats.engine(
            THREE_D,
            Timer {
                busy: 55,
                elapsed: 500,
            },
            None,
        );
        assert_eq!(stats.owners[&4].usage, None);
    }
}
