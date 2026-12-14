use std::{
    collections::HashMap,
    ffi::CStr,
    fs::OpenOptions,
    mem::{offset_of, size_of_val},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    ptr::{null, null_mut},
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::HANDLE,
    System::{
        IO::DeviceIoControl,
        Ioctl::{
            DISK_GEOMETRY_EX, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_STORAGE_QUERY_PROPERTY,
            PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR, STORAGE_PROPERTY_QUERY,
            StorageDeviceProperty,
        },
    },
};

use crate::telemetry::Disk;

struct Drive {
    instance: Arc<str>,
    name: Arc<str>,
    capacity: Option<u64>,
    checked: Option<Instant>,
}

struct Details {
    id: u32,
    instance: Arc<str>,
    model: Option<String>,
    capacity: Option<u64>,
}

#[derive(Default)]
pub(super) struct Drives {
    cache: HashMap<u32, Drive>,
    pending: Option<Receiver<Details>>,
}

impl Drives {
    pub(super) fn begin(&mut self, disks: &mut Vec<Disk>) {
        disks.reserve(self.cache.len());
        let Some(pending) = &self.pending else { return };
        loop {
            match pending.try_recv() {
                Ok(info) => {
                    if let Some(drive) = self.cache.get_mut(&info.id)
                        && Arc::ptr_eq(&drive.instance, &info.instance)
                    {
                        if let Some(model) = info.model {
                            drive.name = label(&model, &info.instance);
                        }
                        drive.capacity = info.capacity.or(drive.capacity);
                    }
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    return;
                }
            }
        }
    }

    pub(super) fn disk<'a>(
        &mut self,
        out: &'a mut Vec<Disk>,
        instance: &str,
    ) -> Option<&'a mut Disk> {
        let id: u32 = instance.split_ascii_whitespace().next()?.parse().ok()?;
        let index = match out.binary_search_by_key(&id, |d| d.id) {
            Ok(index) => return Some(&mut out[index]),
            Err(index) => index,
        };
        let create = || Drive {
            instance: instance.into(),
            name: label(&format!("PhysicalDrive{id}"), instance),
            capacity: None,
            checked: None,
        };
        let drive = self.cache.entry(id).or_insert_with(create);
        if &*drive.instance != instance {
            *drive = create();
        }
        out.insert(
            index,
            Disk {
                id,
                name: Arc::clone(&drive.name),
                capacity: drive.capacity,
                active: None,
                queue: None,
                latency_ms: None,
                read_bps: None,
                write_bps: None,
            },
        );
        Some(&mut out[index])
    }

    pub(super) fn finish(&mut self, disks: &[Disk]) {
        self.cache
            .retain(|id, _| disks.binary_search_by_key(id, |d| d.id).is_ok());
        if self.pending.is_some() {
            return;
        }
        let now = Instant::now();
        let mut due = Vec::new();
        for (&id, drive) in &mut self.cache {
            if drive
                .checked
                .is_none_or(|time| now.duration_since(time) >= Duration::from_secs(300))
            {
                due.push((id, Arc::clone(&drive.instance)));
                drive.checked = Some(now);
            }
        }
        if due.is_empty() {
            return;
        }
        // Opening a sleeping or removable drive can block independently of PDH.
        let (tx, rx) = mpsc::channel();
        if thread::Builder::new()
            .spawn(move || {
                for (id, instance) in due {
                    if let Ok(file) = OpenOptions::new()
                        .access_mode(0)
                        .open(format!(r"\\.\PhysicalDrive{id}"))
                    {
                        let handle = file.as_raw_handle();
                        let info = Details {
                            id,
                            instance,
                            model: model(handle),
                            capacity: capacity(handle),
                        };
                        if tx.send(info).is_err() {
                            break;
                        }
                    }
                }
            })
            .is_ok()
        {
            self.pending = Some(rx);
        }
    }
}

fn label(model: &str, instance: &str) -> Arc<str> {
    match instance.split_once(' ') {
        Some((_, volumes)) if !volumes.trim().is_empty() => {
            format!("{model} ({})", volumes.trim()).into()
        }
        _ => model.into(),
    }
}

fn capacity(handle: HANDLE) -> Option<u64> {
    let mut geometry = DISK_GEOMETRY_EX::default();
    let mut size = 0;
    // SAFETY: The handle is open for synchronous I/O and geometry is writable.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            null(),
            0,
            (&raw mut geometry).cast(),
            size_of_val(&geometry) as u32,
            &mut size,
            null_mut(),
        )
    };
    (ok != 0 && size as usize >= offset_of!(DISK_GEOMETRY_EX, Data) && geometry.DiskSize > 0)
        .then_some(geometry.DiskSize as u64)
}

fn model(handle: HANDLE) -> Option<String> {
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        ..Default::default()
    };
    let mut data = [0u8; 4096];
    let mut size = 0;
    // SAFETY: Both buffers stay live for this synchronous request with their exact sizes.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of_val(&query) as u32,
            data.as_mut_ptr().cast(),
            data.len() as u32,
            &mut size,
            null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    product(data.get(..size as usize)?)
}

fn product(data: &[u8]) -> Option<String> {
    let start = offset_of!(STORAGE_DEVICE_DESCRIPTOR, ProductIdOffset);
    let offset = u32::from_le_bytes(data.get(start..start + 4)?.try_into().ok()?) as usize;
    if offset < offset_of!(STORAGE_DEVICE_DESCRIPTOR, RawDeviceProperties) {
        return None;
    }
    let name = CStr::from_bytes_until_nul(data.get(offset..)?)
        .ok()?
        .to_string_lossy();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_number_reuse_rejects_late_metadata() {
        let mut drives = Drives::default();
        let mut out = Vec::new();
        assert!(drives.disk(&mut out, "_Total").is_none());
        drives.disk(&mut out, "3 E:");
        let info = Details {
            id: 3,
            instance: Arc::clone(&drives.cache[&3].instance),
            model: Some("Old".into()),
            capacity: Some(4096),
        };
        out.clear();
        drives.finish(&out);
        drives.disk(&mut out, "3 E:");
        out.clear();
        let (tx, rx) = mpsc::channel();
        drives.pending = Some(rx);
        tx.send(info).unwrap();
        drives.begin(&mut out);
        assert_eq!(drives.disk(&mut out, "3 E:").unwrap().capacity, None);
        out.clear();
        tx.send(Details {
            id: 3,
            instance: Arc::clone(&drives.cache[&3].instance),
            model: Some("New".into()),
            capacity: Some(8192),
        })
        .unwrap();
        drives.begin(&mut out);
        let disk = drives.disk(&mut out, "3 E:").unwrap();
        assert_eq!(&*disk.name, "New (E:)");
        assert_eq!(disk.capacity, Some(8192));
    }

    #[test]
    fn descriptor_strings_must_be_bounded_and_terminated() {
        let mut data = [0u8; 48];
        data[16..20].copy_from_slice(&40u32.to_le_bytes());
        data[40..].copy_from_slice(b" SSD   \0");
        assert_eq!(product(&data).as_deref(), Some("SSD"));
        assert_eq!(product(&data[..47]), None);
        data[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(product(&data), None);
    }
}
