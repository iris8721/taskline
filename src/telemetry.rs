use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Telemetry {
    pub memory: Option<Memory>,
    pub disks: Vec<Disk>,
    pub adapters: Vec<Adapter>,
    pub gpus: Vec<Gpu>,
    pub activity: BTreeMap<u32, Activity>,
    pub network_status: Option<String>,
    pub gpu_status: Option<String>,
    pub cpu_name: Arc<str>,
    pub cpu_mhz: Option<u32>,
    pub uptime_ms: u64,
    pub interval_ms: u64,
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub commit: u64,
    pub limit: u64,
    pub cache: u64,
    pub paged: u64,
    pub nonpaged: u64,
    pub installed: Option<u64>,
    pub speed_mt: Option<u32>,
    pub slots: Option<(u32, u32)>,
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Disk {
    pub id: u32,
    pub name: Arc<str>,
    pub capacity: Option<u64>,
    pub active: Option<f32>,
    pub read_bps: Option<u64>,
    pub write_bps: Option<u64>,
    pub latency_ms: Option<f32>,
    pub queue: Option<f32>,
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Adapter {
    pub id: u64,
    pub name: Arc<str>,
    pub description: Arc<str>,
    pub link_bps: u64,
    pub up: bool,
    pub rx_bps: Option<u64>,
    pub tx_bps: Option<u64>,
    pub errors: u64,
    pub discarded: u64,
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gpu {
    pub id: u64,
    pub name: Arc<str>,
    pub usage: Option<f32>,
    pub dedicated: Option<u64>,
    pub capacity: Option<u64>,
    pub shared: Option<u64>,
    pub shared_limit: Option<u64>,
    pub engines: BTreeMap<String, f32>,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuBytes {
    #[default]
    Unavailable,
    Measured(u64),
    Recovered(u64),
    Invalid,
}

impl GpuBytes {
    pub fn value(self) -> Option<u64> {
        match self {
            Self::Measured(n) | Self::Recovered(n) => Some(n),
            Self::Unavailable | Self::Invalid => None,
        }
    }
    fn unavailable(&self) -> bool {
        *self == Self::Unavailable
    }
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    #[serde(default)]
    pub classes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<Arc<str>>,
    pub path: Option<Arc<str>>,
    pub user: Option<Arc<str>>,
    pub publisher: Option<Arc<str>>,
    #[serde(skip)]
    pub command: Option<Arc<str>>,
    pub gpu: Option<f32>,
    #[serde(default, skip_serializing_if = "GpuBytes::unavailable")]
    pub gpu_dedicated: GpuBytes,
    #[serde(default, skip_serializing_if = "GpuBytes::unavailable")]
    pub gpu_shared: GpuBytes,
    pub rx_bps: Option<u64>,
    pub tx_bps: Option<u64>,
}
