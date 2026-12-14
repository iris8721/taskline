use super::drives::Drives;
use crate::{
    pdh::{self, scalar},
    telemetry::Disk,
};
use windows_sys::Win32::System::Performance::PDH_HCOUNTER;

type Metric = (PDH_HCOUNTER, fn(&mut Disk, f64));

pub(super) struct Query {
    query: pdh::Query,
    disks: [Metric; 5],
    frequency: PDH_HCOUNTER,
    performance: PDH_HCOUNTER,
    buffer: pdh::Formatted,
}

impl Query {
    pub(super) fn open() -> Option<Self> {
        let query = pdh::Query::open()?;
        Some(Self {
            disks: [
                (
                    query.add(cr"\PhysicalDisk(*)\Current Disk Queue Length"),
                    |d, v| d.queue = Some(v as f32),
                ),
                (query.add(cr"\PhysicalDisk(*)\% Idle Time"), |d, v| {
                    d.active = Some((100.0 - v).clamp(0.0, 100.0) as f32)
                }),
                (
                    query.add(cr"\PhysicalDisk(*)\Disk Read Bytes/sec"),
                    |d, v| d.read_bps = Some(v.round() as u64),
                ),
                (
                    query.add(cr"\PhysicalDisk(*)\Disk Write Bytes/sec"),
                    |d, v| d.write_bps = Some(v.round() as u64),
                ),
                (
                    query.add(cr"\PhysicalDisk(*)\Avg. Disk sec/Transfer"),
                    |d, v| d.latency_ms = Some((v * 1000.0) as f32),
                ),
            ],
            frequency: query.add(cr"\Processor Information(_Total)\Processor Frequency"),
            performance: query.add(cr"\Processor Information(_Total)\% Processor Performance"),
            buffer: pdh::Formatted::default(),
            query,
        })
    }

    pub(super) fn sample(
        &mut self,
        nominal: u32,
        out: &mut Vec<Disk>,
        drives: &mut Drives,
    ) -> Option<u32> {
        if !self.query.collect() {
            return None;
        }
        drives.begin(out);
        for &(counter, set) in &self.disks {
            if counter.is_null() {
                continue;
            }
            for (instance, reading) in self.buffer.read(counter) {
                if let (Some(disk), Some(value)) = (drives.disk(out, instance), reading) {
                    set(disk, value);
                }
            }
        }
        drives.finish(out);
        // Relative performance includes boost, unlike the frequency gauge on some CPUs.
        let mhz = scalar(self.performance)
            .map(|percent| nominal as f64 * percent / 100.0)
            .filter(|&v| v > 0.0)
            .or_else(|| scalar(self.frequency))?;
        (mhz > 0.0).then(|| mhz.round() as u32)
    }
}
