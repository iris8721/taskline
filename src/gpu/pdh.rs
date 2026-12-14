use crate::pdh;
use std::ffi::CStr;
use windows_sys::Win32::System::Performance::PDH_HCOUNTER;

#[derive(Clone, Copy)]
pub(super) enum Counter {
    Engine,
    Dedicated,
    Shared,
    ProcessDedicated,
    ProcessShared,
    ProcessLocal,
    ProcessNonLocal,
}

const PATHS: [&CStr; 7] = [
    cr"\GPU Engine(*)\Utilization Percentage",
    cr"\GPU Adapter Memory(*)\Dedicated Usage",
    cr"\GPU Adapter Memory(*)\Shared Usage",
    cr"\GPU Process Memory(*)\Dedicated Usage",
    cr"\GPU Process Memory(*)\Shared Usage",
    cr"\GPU Process Memory(*)\Local Usage",
    cr"\GPU Process Memory(*)\Non Local Usage",
];

pub(super) struct Query {
    query: pdh::Query,
    counters: [PDH_HCOUNTER; PATHS.len()],
    buffer: pdh::Raw,
}

impl Query {
    pub fn open() -> Option<Self> {
        let query = pdh::Query::open()?;
        let counters = PATHS.map(|path| query.add(path));
        counters
            .iter()
            .any(|counter| !counter.is_null())
            .then_some(Self {
                query,
                counters,
                buffer: pdh::Raw::default(),
            })
    }

    pub fn collect(&mut self) -> bool {
        self.query.collect()
    }

    pub fn read(&mut self, which: Counter, mut visit: impl FnMut(&str, u64, u64)) -> bool {
        let counter = self.counters[which as usize];
        if counter.is_null() {
            return false;
        }
        let mut valid = false;
        for (name, value, ticks) in self.buffer.read(counter) {
            valid = true;
            visit(name, value, ticks);
        }
        valid
    }
}
