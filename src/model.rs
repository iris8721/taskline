use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProcessId {
    pub pid: u32,
    pub created: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Process {
    pub id: ProcessId,
    pub name: Arc<str>,
    pub parent_pid: u32,
    pub threads: u32,
    pub handles: u32,
    pub memory: u64,
    pub cpu: Option<f32>,
    pub read_bps: Option<u64>,
    pub write_bps: Option<u64>,
}

#[derive(Debug, PartialEq)]
pub struct Snapshot {
    pub at_ms: u64,
    pub clock_ms: u64,
    pub cpu: Option<f32>,
    pub cores: Vec<f32>,
    pub memory_used: u64,
    pub memory_total: u64,
    pub processes: Vec<Process>,
    pub telemetry: crate::telemetry::Telemetry,
}

impl Snapshot {
    pub fn get(&self, id: ProcessId) -> Option<&Process> {
        self.processes.iter().find(|p| p.id == id)
    }
}
