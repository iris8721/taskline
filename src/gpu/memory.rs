use super::{Counter, Device, Gpu, Owner, Query, add, device, gpu, process};
use crate::telemetry::GpuBytes;
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Counters {
    adapters: HashMap<Device, Bounds>,
    processes: HashMap<(u32, Device), Raw>,
}

#[derive(Default)]
struct Bounds {
    dedicated: Option<u64>,
    shared: Option<u64>,
}

#[derive(Default)]
struct Raw {
    dedicated: Option<u64>,
    shared: Option<u64>,
    local: Option<u64>,
    nonlocal: Option<u64>,
}

#[derive(Debug, PartialEq)]
pub(super) struct Memory {
    pub dedicated: GpuBytes,
    pub shared: GpuBytes,
}

fn reconcile(
    segment: Option<u64>,
    legacy: Option<u64>,
    used: Option<u64>,
    limit: Option<u64>,
) -> GpuBytes {
    let exceeds = |n| used.is_some_and(|total| n > total) || limit.is_some_and(|max| n > max);
    match segment.or(legacy) {
        None => GpuBytes::Unavailable,
        Some(n) if exceeds(n) => GpuBytes::Invalid,
        Some(n) if legacy.is_some_and(exceeds) => GpuBytes::Recovered(n),
        Some(_) if segment.is_none() && used.is_none() && limit.is_none() => GpuBytes::Unavailable,
        Some(n) => GpuBytes::Measured(n),
    }
}

impl Raw {
    fn resolve(&self, adapter: &Bounds, hardware: Option<&Gpu>) -> Memory {
        // On UMA the local pool includes system memory. Only split it when the
        // shared counter establishes which pool it belongs to. See Microsoft KB 4490156.
        let (dedicated, shared) = match (self.local, self.nonlocal, self.shared) {
            (Some(local), Some(nonlocal), _) if nonlocal > 0 => (Some(local), Some(nonlocal)),
            (Some(local), Some(0), Some(0)) => (Some(local), Some(0)),
            (Some(local), Some(0), Some(system)) if local == system => (Some(0), Some(system)),
            _ => (None, None),
        };
        Memory {
            dedicated: reconcile(
                dedicated,
                self.dedicated,
                adapter.dedicated,
                hardware.and_then(|g| g.capacity),
            ),
            shared: reconcile(
                shared,
                self.shared,
                adapter.shared,
                hardware.and_then(|g| g.shared_limit),
            ),
        }
    }
}

fn combine(a: GpuBytes, b: GpuBytes) -> GpuBytes {
    use GpuBytes::*;
    match (a, b) {
        (Invalid, _) | (_, Invalid) => Invalid,
        (Unavailable, _) | (_, Unavailable) => Unavailable,
        (Measured(a), Measured(b)) => a.checked_add(b).map_or(Invalid, Measured),
        (Recovered(a), Measured(b) | Recovered(b)) | (Measured(a), Recovered(b)) => {
            a.checked_add(b).map_or(Invalid, Recovered)
        }
    }
}

impl Counters {
    pub fn sample(
        &mut self,
        query: &mut Query,
        hardware: Option<&[Gpu]>,
        gpus: &mut Vec<Gpu>,
        owners: &mut HashMap<u32, Owner>,
    ) -> (bool, bool) {
        self.adapters.clear();
        let dedicated = query.read(Counter::Dedicated, |name, bytes, _| {
            if let Some((device, "")) = device(name, hardware) {
                self.adapters.entry(device).or_default().dedicated = Some(bytes);
            }
        });
        let shared = query.read(Counter::Shared, |name, bytes, _| {
            if let Some((device, "")) = device(name, hardware) {
                self.adapters.entry(device).or_default().shared = Some(bytes);
            }
        });
        for (key, amount) in &self.adapters {
            let target = gpu(gpus, key.luid);
            if let Some(bytes) = amount.dedicated {
                add(&mut target.dedicated, bytes);
            }
            if let Some(bytes) = amount.shared {
                add(&mut target.shared, bytes);
            }
        }
        self.processes.clear();
        for counter in [
            Counter::ProcessDedicated,
            Counter::ProcessShared,
            Counter::ProcessLocal,
            Counter::ProcessNonLocal,
        ] {
            query.read(counter, |name, bytes, _| {
                if let Some((pid, device, "")) = process(name, hardware)
                    && owners.contains_key(&pid)
                {
                    let row = self.processes.entry((pid, device)).or_default();
                    match counter {
                        Counter::ProcessDedicated => row.dedicated = Some(bytes),
                        Counter::ProcessShared => row.shared = Some(bytes),
                        Counter::ProcessLocal => row.local = Some(bytes),
                        Counter::ProcessNonLocal => row.nonlocal = Some(bytes),
                        _ => unreachable!(),
                    }
                }
            });
        }
        self.finish(hardware, owners);
        (dedicated && shared, !self.processes.is_empty())
    }

    fn finish(&self, hardware: Option<&[Gpu]>, owners: &mut HashMap<u32, Owner>) {
        let unknown = Bounds::default();
        for (&(pid, key), raw) in &self.processes {
            let Some(owner) = owners.get_mut(&pid) else {
                continue;
            };
            let hardware = hardware.and_then(|cards| cards.iter().find(|g| g.id == key.luid));
            let memory = raw.resolve(self.adapters.get(&key).unwrap_or(&unknown), hardware);
            if let Some(total) = &mut owner.memory {
                total.dedicated = combine(total.dedicated, memory.dedicated);
                total.shared = combine(total.shared, memory.shared);
            } else {
                owner.memory = Some(memory);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::ProcessId, telemetry::GpuBytes::*};
    const MIB: u64 = 1024 * 1024;

    #[test]
    fn inflated_dedicated_counter_is_replaced_by_local_usage_not_adapter_total() {
        let bounds = Bounds {
            dedicated: Some(2417 * MIB),
            shared: Some(343 * MIB),
        };
        let raw = Raw {
            dedicated: Some(51130 * MIB),
            shared: Some(23 * MIB),
            local: Some(684 * MIB),
            nonlocal: Some(23 * MIB),
        };
        assert_eq!(
            raw.resolve(&bounds, None),
            Memory {
                dedicated: Recovered(684 * MIB),
                shared: Measured(23 * MIB)
            }
        );
        let old = Raw { local: None, ..raw };
        assert_eq!(old.resolve(&bounds, None).dedicated, Invalid);
        assert_eq!(old.resolve(&bounds, None).shared, Measured(23 * MIB));
    }

    #[test]
    fn unified_local_bytes_are_not_also_charged_as_vram() {
        let raw = Raw {
            dedicated: Some(0),
            shared: Some(36 * MIB),
            local: Some(36 * MIB),
            nonlocal: Some(0),
        };
        let bounds = Bounds {
            dedicated: Some(0),
            shared: Some(38 * MIB),
        };
        assert_eq!(
            raw.resolve(&bounds, None),
            Memory {
                dedicated: Measured(0),
                shared: Measured(36 * MIB)
            }
        );
    }

    #[test]
    fn missing_invalid_and_zero_readings_are_distinct() {
        assert_eq!(reconcile(None, None, Some(0), None), Unavailable);
        assert_eq!(reconcile(None, Some(0), Some(0), None), Measured(0));
        assert_eq!(reconcile(None, Some(55), None, None), Unavailable);
        assert_eq!(reconcile(Some(55), Some(900), None, Some(50)), Invalid);
        assert_eq!(
            reconcile(Some(10), Some(12), Some(40), Some(50)),
            Measured(10)
        );
        assert_eq!(combine(Measured(99), Unavailable), Unavailable);
        assert_eq!(combine(Measured(u64::MAX), Measured(1)), Invalid);
    }

    #[test]
    fn linked_devices_are_checked_separately_before_summing_and_bad_pool_does_not_poison_other_pool()
     {
        let mut c = Counters::default();
        let mut owners = HashMap::from([(
            4,
            Owner {
                id: ProcessId { pid: 4, created: 1 },
                usage: None,
                memory: None,
            },
        )]);
        for (physical, used, claimed) in [(0, 40, 60), (1, 100, 20)] {
            let key = Device { luid: 55, physical };
            c.adapters.insert(
                key,
                Bounds {
                    dedicated: Some(used),
                    shared: Some(90),
                },
            );
            c.processes.insert(
                (4, key),
                Raw {
                    dedicated: Some(claimed),
                    shared: Some(5),
                    ..Raw::default()
                },
            );
        }
        c.finish(None, &mut owners);
        assert_eq!(
            owners[&4].memory,
            Some(Memory {
                dedicated: Invalid,
                shared: Measured(10)
            })
        );
    }
}
