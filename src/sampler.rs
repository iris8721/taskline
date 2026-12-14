mod native;

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::highlight::Kind;
use crate::model::{Process, ProcessId, Snapshot};
use crate::telemetry::Telemetry;
use windows_sys::Win32::System::WindowsProgramming::SYSTEM_THREAD_INFORMATION;

#[derive(Default)]
pub struct Sampler {
    start: Option<Instant>,
    last: Option<Instant>,
    buffer: Vec<u64>,
    ram: crate::hardware::memory::Ram,
    previous: Frame,
    next: Frame,
}

#[derive(Default)]
struct Frame {
    cores: Vec<Core>,
    processes: HashMap<ProcessId, Tracked>,
}

struct Tracked {
    name: Arc<str>,
    kernel: u64,
    user: u64,
    read: u64,
    write: u64,
}

struct Core {
    group: u16,
    idle: u64,
    kernel: u64,
    user: u64,
}

impl Sampler {
    pub fn sample(&mut self) -> io::Result<Snapshot> {
        let table = native::process_table(&mut self.buffer)?;
        let now = Instant::now();
        let clock_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_millis() as u64;
        native::read_cores(&mut self.next.cores)?;
        let mut telemetry = Telemetry::default();
        let (memory_used, memory_total) = match self.ram.sample() {
            Some((used, total, detail)) => {
                telemetry.memory = Some(detail);
                (used, total)
            }
            None => native::memory()?,
        };

        let elapsed = self
            .last
            .map(|last| now.duration_since(last))
            .unwrap_or_default();
        let mut cores = Vec::new();
        let load = cpu_load(&self.previous.cores, &self.next.cores, &mut cores);
        let capacity = load.map(|(_, ticks)| ticks);
        let mut processes = Vec::with_capacity(self.previous.processes.len() + 8);
        self.next.processes.clear();
        native::visit(table, |entry, image, threads| {
            if entry.pid != 0 {
                if let Some(kind) = suspension(threads) {
                    telemetry
                        .activity
                        .entry(entry.pid as u32)
                        .or_default()
                        .classes = kind.bit();
                }
                processes.push(
                    self.next
                        .process(&self.previous, entry, image, elapsed, capacity),
                );
            }
        })?;

        std::mem::swap(&mut self.previous, &mut self.next);
        self.last = Some(now);
        let at_ms = now
            .duration_since(*self.start.get_or_insert(now))
            .as_millis() as u64;
        Ok(Snapshot {
            at_ms,
            clock_ms,
            cpu: load.map(|(usage, _)| usage),
            cores,
            memory_used,
            memory_total,
            processes,
            telemetry,
        })
    }
}

fn suspension(threads: &[SYSTEM_THREAD_INFORMATION]) -> Option<Kind> {
    const WAITING: u32 = 5;
    const SUSPENDED: u32 = 5;
    const WR_SUSPENDED: u32 = 12;
    let suspended = |t: &SYSTEM_THREAD_INFORMATION| {
        t.ThreadState == WAITING && matches!(t.WaitReason, SUSPENDED | WR_SUSPENDED)
    };
    let (first, rest) = threads.split_first()?;
    let state = suspended(first);
    if rest.iter().any(|thread| suspended(thread) != state) {
        Some(Kind::Partial)
    } else {
        state.then_some(Kind::Suspended)
    }
}

impl Frame {
    fn process(
        &mut self,
        previous: &Self,
        entry: &native::ProcessInfo,
        image: &[u16],
        elapsed: Duration,
        capacity: Option<u64>,
    ) -> Process {
        let id = ProcessId {
            pid: entry.pid as u32,
            created: entry.created,
        };
        let old = previous.processes.get(&id);
        let name = match old {
            Some(old) => Arc::clone(&old.name),
            None if image.is_empty() => Arc::from(format!("PID {}", id.pid)),
            None => Arc::from(String::from_utf16_lossy(image)),
        };
        let cpu = old.and_then(|old| {
            let kernel = entry.kernel.checked_sub(old.kernel)?;
            let user = entry.user.checked_sub(old.user)?;
            Some(percent(kernel.checked_add(user)?, capacity?))
        });
        self.processes.insert(
            id,
            Tracked {
                name: Arc::clone(&name),
                kernel: entry.kernel,
                user: entry.user,
                read: entry.read,
                write: entry.write,
            },
        );
        Process {
            id,
            name,
            parent_pid: entry.parent_pid as u32,
            threads: entry.threads,
            handles: entry.handles,
            memory: entry.working_set as u64,
            cpu,
            read_bps: old.and_then(|old| rate(old.read, entry.read, elapsed)),
            write_bps: old.and_then(|old| rate(old.write, entry.write, elapsed)),
        }
    }
}

fn rate(before: u64, after: u64, elapsed: Duration) -> Option<u64> {
    if elapsed.is_zero() {
        return None;
    }
    let bytes = after.checked_sub(before)?;
    if bytes == 0 {
        return Some(0);
    }
    (u128::from(bytes) * 1_000_000_000 / elapsed.as_nanos())
        .try_into()
        .ok()
}

fn percent(ticks: u64, total: u64) -> f32 {
    (100.0 * ticks.min(total) as f64 / total as f64) as f32
}

fn cpu_load(previous: &[Core], current: &[Core], cores: &mut Vec<f32>) -> Option<(f32, u64)> {
    if previous.len() != current.len() || current.is_empty() {
        return None;
    }
    let mut usage = Vec::with_capacity(current.len());
    let mut busy = 0u64;
    let mut capacity = 0u64;
    for (old, new) in previous.iter().zip(current) {
        if old.group != new.group {
            return None;
        }
        // Kernel time includes idle. Use the same machine-wide tick delta for processes.
        let kernel = new.kernel.checked_sub(old.kernel)?;
        let user = new.user.checked_sub(old.user)?;
        let total = kernel.checked_add(user)?;
        if total == 0 {
            return None;
        }
        let used = total.saturating_sub(new.idle.checked_sub(old.idle)?);
        usage.push(percent(used, total));
        busy = busy.checked_add(used)?;
        capacity = capacity.checked_add(total)?;
    }
    *cores = usage;
    Some((percent(busy, capacity), capacity))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core(kernel: u64, user: u64, idle: u64) -> Core {
        Core {
            group: 0,
            kernel,
            user,
            idle,
        }
    }

    #[test]
    fn suspension_requires_waiting_threads_and_distinguishes_partial() {
        let thread = |state, reason| SYSTEM_THREAD_INFORMATION {
            ThreadState: state,
            WaitReason: reason,
            ..Default::default()
        };
        let running = thread(2, 5);
        let suspended = thread(5, 5);
        assert_eq!(suspension(&[]), None);
        assert_eq!(suspension(&[running, thread(5, 6)]), None);
        assert_eq!(suspension(&[running, suspended]), Some(Kind::Partial));
        assert_eq!(
            suspension(&[thread(5, 12), suspended]),
            Some(Kind::Suspended)
        );
    }

    #[test]
    fn cpu_uses_total_ticks_not_mean_of_percentages() {
        let before = [core(200, 20, 50), core(100, 50, 20)];
        let after = [core(260, 60, 75), core(400, 50, 320)];
        let mut cores = Vec::new();
        assert_eq!(cpu_load(&before, &after, &mut cores), Some((18.75, 400)));
        assert_eq!(cores, [75.0, 0.0]);
    }

    #[test]
    fn no_partial_cpu_readings_on_reset_or_topology_change() {
        let before = [core(100, 50, 20), core(80, 10, 30)];
        let mut after = [core(150, 70, 40), core(70, 60, 40)];
        let mut cores = Vec::new();
        assert_eq!(cpu_load(&before, &after, &mut cores), None);
        assert!(cores.is_empty());
        assert_eq!(cpu_load(&before, &after[..1], &mut cores), None);
        after[1].kernel = 100;
        after[1].group = 1;
        assert_eq!(cpu_load(&before, &after, &mut cores), None);
        assert_eq!(cpu_load(&before, &before, &mut cores), None);
    }

    #[test]
    fn rates_handle_fractional_intervals_resets_and_overflow() {
        assert_eq!(rate(12, 112, Duration::from_millis(125)), Some(800));
        assert_eq!(rate(10, 9, Duration::from_secs(1)), None);
        assert_eq!(rate(10, 20, Duration::ZERO), None);
        assert_eq!(rate(10, 10, Duration::ZERO), None);
        assert_eq!(rate(10, 10, Duration::from_secs(1)), Some(0));
        assert_eq!(rate(0, u64::MAX, Duration::from_secs(1)), Some(u64::MAX));
        assert_eq!(rate(0, u64::MAX, Duration::from_nanos(1)), None);
    }

    #[test]
    fn samples_current_process_without_opening_it() -> io::Result<()> {
        let mut sampler = Sampler::default();
        let first = sampler.sample()?;
        assert_eq!(first.cpu, None);
        assert!(first.cores.is_empty());
        assert!(first.memory_total > 0 && first.memory_used <= first.memory_total);
        let me = first
            .processes
            .iter()
            .find(|p| p.id.pid == std::process::id())
            .unwrap();
        assert!(me.id.created > 0 && me.memory > 0 && me.threads > 0 && me.handles > 0);
        assert_eq!((me.cpu, me.read_bps, me.write_bps), (None, None, None));
        let second = sampler.sample()?;
        let again = second.get(me.id).unwrap();
        assert!(Arc::ptr_eq(&me.name, &again.name));
        assert!(second.at_ms >= first.at_ms);
        Ok(())
    }
}
