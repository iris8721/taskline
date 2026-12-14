mod adapters;
mod counters;
mod drives;
pub(crate) mod memory;

use std::{mem::size_of_val, sync::Arc};

use windows_sys::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RRF_ZEROONFAILURE, RegGetValueW,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::w;

use crate::model::Snapshot;

pub struct Hardware {
    cpu: Arc<str>,
    nominal_mhz: u32,
    adapters: adapters::Adapters,
    counters: Option<counters::Query>,
    drives: drives::Drives,
}

impl Default for Hardware {
    fn default() -> Self {
        let key = w!(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
        let mut name = [0u16; 256];
        let mut mhz = 0u32;
        // SAFETY: The requested registry types match the output buffers and byte counts.
        unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key,
                w!("ProcessorNameString"),
                RRF_RT_REG_SZ | RRF_ZEROONFAILURE,
                std::ptr::null_mut(),
                name.as_mut_ptr().cast(),
                &mut (size_of_val(&name) as u32),
            );
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key,
                w!("~MHz"),
                RRF_RT_REG_DWORD | RRF_ZEROONFAILURE,
                std::ptr::null_mut(),
                (&raw mut mhz).cast(),
                &mut 4,
            );
        }
        Self {
            cpu: String::from_utf16_lossy(wide(&name)).trim().into(),
            nominal_mhz: mhz,
            adapters: adapters::Adapters::default(),
            counters: counters::Query::open(),
            drives: drives::Drives::default(),
        }
    }
}

impl Hardware {
    pub fn sample(&mut self, s: &mut Snapshot) {
        let t = &mut s.telemetry;
        // SAFETY: GetTickCount64 takes no arguments.
        t.uptime_ms = unsafe { GetTickCount64() };
        t.cpu_name = Arc::clone(&self.cpu);
        self.adapters.sample(&mut t.adapters);
        t.disks.clear();
        t.cpu_mhz = self
            .counters
            .as_mut()
            .and_then(|query| query.sample(self.nominal_mhz, &mut t.disks, &mut self.drives));
    }
}

fn wide(text: &[u16]) -> &[u16] {
    &text[..text.iter().position(|&c| c == 0).unwrap_or(text.len())]
}
