use super::{User, commands::Commands, icons::local, image, open};
use crate::model::{ProcessId, Snapshot};
use std::{
    collections::{HashMap, hash_map::Entry},
    os::windows::io::AsRawHandle,
    ptr::{null, null_mut},
    sync::Arc,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{Foundation::HANDLE, Security::LookupAccountSidW, Storage::FileSystem::*},
    core::w,
};

type Text = Option<Arc<str>>;

fn account(sid: &[u8]) -> Text {
    let mut name = [0; 257];
    let mut domain = [0; 256];
    let (mut n, mut d, mut kind) = (name.len() as u32, domain.len() as u32, 0);
    // SAFETY: sid comes from TokenUser and is read-only. Both buffer lengths count WCHARs.
    if unsafe {
        LookupAccountSidW(
            null(),
            sid.as_ptr().cast_mut().cast(),
            name.as_mut_ptr(),
            &mut n,
            domain.as_mut_ptr(),
            &mut d,
            &mut kind,
        )
    } == 0
        || n == 0
    {
        return None;
    }
    let mut text = String::from_utf16(&domain[..d as usize]).ok()?;
    if !text.is_empty() {
        text.push('\\');
    }
    text.push_str(&String::from_utf16(&name[..n as usize]).ok()?);
    Some(text.into())
}

fn resource(block: &[u16], key: *const u16, bytes: bool) -> Option<&[u16]> {
    let mut value = null_mut();
    let mut length = 0;
    // SAFETY: block is a loaded version resource and key is a terminated sub-block name.
    if unsafe { VerQueryValueW(block.as_ptr().cast(), key, &mut value, &mut length) } == 0 {
        return None;
    }
    let offset = value.addr().checked_sub(block.as_ptr().addr())?;
    if !offset.is_multiple_of(2) {
        return None;
    }
    let units = if bytes { length / 2 } else { length };
    block.get(offset / 2..)?.get(..units as usize)
}

fn company(path: &[u16], block: &mut Vec<u16>) -> Text {
    if !local(path) {
        return None;
    }
    let mut unused = 0;
    // SAFETY: path is a terminated image name and size is the resource size in bytes.
    let size = unsafe { GetFileVersionInfoSizeW(path.as_ptr(), &mut unused) };
    if !(1..=1_048_576).contains(&size) {
        return None;
    }
    block.resize((size as usize).div_ceil(2), 0);
    // SAFETY: block has space for at least size bytes.
    if unsafe { GetFileVersionInfoW(path.as_ptr(), 0, size, block.as_mut_ptr().cast()) } == 0 {
        return None;
    }
    let languages = resource(block, w!("\\VarFileInfo\\Translation"), true)?;
    for pair in languages.as_chunks::<2>().0.iter().take(16) {
        let key = format!(
            "\\StringFileInfo\\{:04x}{:04x}\\CompanyName\0",
            pair[0], pair[1]
        );
        let key: Vec<_> = key.encode_utf16().collect();
        if let Some(name) = resource(block, key.as_ptr(), false)
            && let Ok(text) = String::from_utf16(name.strip_suffix(&[0]).unwrap_or(name))
            && !text.trim().is_empty()
        {
            return Some(Arc::from(text.trim()));
        }
    }
    None
}

#[derive(Default)]
struct Details {
    path: Text,
    user: Text,
    publisher: Text,
    deferred: bool,
    seen: bool,
}

#[derive(Default)]
struct Lookup {
    users: HashMap<Vec<u8>, Text>,
    publishers: HashMap<Arc<str>, Text>,
    path: Vec<u16>,
    version: Vec<u16>,
}

impl Lookup {
    fn image_details(&mut self, raw: HANDLE, info: &mut Details, enrich: bool) {
        let key = if let Some(path) = &info.path {
            if let Some(publisher) = self.publishers.get(path) {
                info.publisher.clone_from(publisher);
                return;
            }
            self.path.clear();
            self.path.extend(path.encode_utf16());
            self.path.push(0);
            path
        } else {
            let Ok(path) = image(raw, &mut self.path) else {
                return;
            };
            let Ok(name) = String::from_utf16(&path[..path.len() - 1]) else {
                return;
            };
            if let Some((key, publisher)) = self.publishers.get_key_value(name.as_str()) {
                info.path = Some(key.clone());
                info.publisher.clone_from(publisher);
                return;
            }
            info.path.insert(Arc::from(name))
        };
        if enrich {
            if self.publishers.len() >= 1024 {
                self.publishers.clear();
            }
            info.publisher = company(&self.path, &mut self.version);
            self.publishers.insert(key.clone(), info.publisher.clone());
        }
    }

    fn query(&mut self, id: ProcessId, info: &mut Details, enrich: bool) {
        info.deferred = false;
        let Ok(handle) = open(id, 0) else { return };
        let raw = handle.as_raw_handle();
        info.deferred = !enrich;
        self.image_details(raw, info, enrich);
        if enrich && let Ok(sid) = User::new().read(raw) {
            if let Some(user) = self.users.get(sid) {
                info.user = user.clone();
            } else {
                if self.users.len() >= 128 {
                    self.users.clear();
                }
                info.user = account(sid);
                self.users.insert(sid.to_vec(), info.user.clone());
            }
        }
    }
}

#[derive(Default)]
pub struct Metadata {
    processes: HashMap<ProcessId, Details>,
    lookup: Lookup,
    commands: Commands,
}

impl Metadata {
    pub fn set_commands(&mut self, enable: bool) {
        self.commands.set_enabled(enable);
    }

    pub fn sample(&mut self, s: &mut Snapshot) {
        let deadline = Instant::now() + Duration::from_millis(12);
        let mut budget = 64;
        for process in &s.processes {
            let id = process.id;
            let activity = s.telemetry.activity.entry(id.pid).or_default();
            activity.command = None;
            let (info, new) = match self.processes.entry(id) {
                Entry::Vacant(entry) => (entry.insert(Details::default()), true),
                Entry::Occupied(entry) => (entry.into_mut(), false),
            };
            // The image path keys app history; only publisher and account lookups may lag.
            if new || info.deferred {
                let enrich = budget > 0 && Instant::now() < deadline;
                if new || enrich {
                    budget -= i32::from(enrich);
                    self.lookup.query(id, info, enrich);
                }
            }
            info.seen = true;
            activity.path = info.path.clone();
            activity.publisher = info.publisher.clone();
            activity.user = info.user.clone();
        }
        self.processes
            .retain(|_, info| std::mem::take(&mut info.seen));
        self.commands.sample(s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Process;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    #[test]
    fn metadata_does_not_follow_a_recycled_pid_or_replace_counters() {
        // SAFETY: This borrowed pseudo-handle always identifies the test process.
        let created = super::super::created(unsafe { GetCurrentProcess() }).unwrap();
        let pid = std::process::id();
        let mut snapshot = Snapshot {
            at_ms: 0,
            clock_ms: 0,
            cpu: None,
            cores: Vec::new(),
            memory_used: 0,
            memory_total: 0,
            telemetry: Default::default(),
            processes: vec![Process {
                id: ProcessId { pid, created },
                name: Arc::from("test"),
                parent_pid: 0,
                threads: 1,
                handles: 0,
                memory: 0,
                cpu: None,
                read_bps: None,
                write_bps: None,
            }],
        };
        let activity = snapshot.telemetry.activity.entry(pid).or_default();
        activity.rx_bps = Some(451);
        activity.gpu = Some(0.0);
        let mut metadata = Metadata::default();
        metadata.sample(&mut snapshot);
        let activity = snapshot.telemetry.activity.get_mut(&pid).unwrap();
        assert!(
            activity
                .path
                .as_deref()
                .is_some_and(|s| std::path::Path::new(s).is_absolute())
        );
        assert!(
            activity
                .user
                .as_deref()
                .is_some_and(|s| !s.is_empty() && !s.contains('\0'))
        );
        let expected = activity.path.clone();
        let info = metadata
            .processes
            .get_mut(&snapshot.processes[0].id)
            .unwrap();
        info.path = None;
        info.deferred = true;
        metadata.sample(&mut snapshot);
        let activity = snapshot.telemetry.activity.get_mut(&pid).unwrap();
        assert_eq!(activity.path, expected);

        activity.command = Some(Arc::from("previous invocation"));
        snapshot.processes[0].id.created += 1;
        metadata.sample(&mut snapshot);
        let activity = &snapshot.telemetry.activity[&pid];
        assert!(activity.path.is_none() && activity.user.is_none() && activity.command.is_none());
        assert_eq!((activity.rx_bps, activity.gpu), (Some(451), Some(0.0)));
        snapshot.processes.clear();
        snapshot.telemetry.activity.clear();
        metadata.sample(&mut snapshot);
        assert!(snapshot.telemetry.activity.is_empty());
    }
}
