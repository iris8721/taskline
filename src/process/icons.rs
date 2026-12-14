mod bitmap;
mod source;

pub(crate) use source::startup_icon_path;

use crate::icon_store::{self, Catalog};
use bitmap::Images;
use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
    io,
    ptr::{null, null_mut},
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
};
use windows_sys::Win32::{
    Foundation::{HWND, RPC_E_CHANGED_MODE},
    Storage::FileSystem::GetDriveTypeW,
    System::{Com::*, WindowsProgramming::DRIVE_FIXED},
    UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName},
};

struct Apartment(bool);

fn hresult(hr: i32) -> io::Result<()> {
    if hr < 0 {
        Err(io::Error::from_raw_os_error(hr))
    } else {
        Ok(())
    }
}

impl Apartment {
    fn enter() -> io::Result<Self> {
        // SAFETY: Null is reserved. A different existing apartment remains borrowed.
        let result = unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) };
        if result == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        hresult(result)?;
        Ok(Self(true))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Balanced on the thread that called CoInitializeEx.
            unsafe { CoUninitialize() };
        }
    }
}

pub(super) fn local(path: &[u16]) -> bool {
    let [drive, 58, 92, ..] = path else {
        return false;
    };
    if !u8::try_from(*drive).is_ok_and(|d| d.is_ascii_alphabetic()) {
        return false;
    }
    let root = [*drive, 58, 92, 0];
    // SAFETY: root is a NUL-terminated drive root, never a UNC or device name.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED }
}

pub(super) fn reveal(path: &[u16]) -> io::Result<()> {
    if !local(path) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Not a local fixed-drive path",
        ));
    }
    let _com = Apartment::enter()?;
    let mut item = null_mut();
    // SAFETY: QueryFullProcessImageNameW terminated path. Zero children selects the
    // absolute item itself; Shell borrows the PIDL only through the synchronous call.
    unsafe {
        hresult(SHParseDisplayName(
            path.as_ptr(),
            null_mut(),
            &mut item,
            0,
            null_mut(),
        ))?;
        let result = SHOpenFolderAndSelectItems(item, 0, null(), 0);
        CoTaskMemFree(item.cast());
        hresult(result)
    }
}

const LIMIT: usize = 2048;
type Pixels = Arc<[u8]>;

struct Request {
    key: Arc<str>,
    executable: Option<Box<str>>,
}

struct Worker {
    send: SyncSender<Request>,
    ready: Receiver<(Arc<str>, Option<Pixels>)>,
}

impl Worker {
    fn start() -> io::Result<Self> {
        let (send, requests) = mpsc::sync_channel::<Request>(LIMIT);
        let (results, ready) = mpsc::channel();
        thread::Builder::new()
            .name("Taskline icons".into())
            .spawn(move || {
                let Ok(_com) = Apartment::enter() else { return };
                for Request { key, executable } in requests {
                    let pixels = match key.strip_prefix("app:") {
                        Some(id) => bitmap::packaged(id)
                            .or_else(|| executable.as_deref().and_then(source::file)),
                        None => source::file(&key),
                    };
                    if results.send((key, pixels)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self { send, ready })
    }
}

fn key<'a>(path: Option<&'a str>, app_id: Option<&str>) -> Option<Cow<'a, str>> {
    if let Some(name) = icon_store::key(None, app_id) {
        return Some(Cow::Owned(name));
    }
    path.filter(|s| !s.is_empty()).map(Cow::Borrowed)
}

#[derive(Default)]
struct Cached {
    index: Option<i32>,
    pixels: Option<Pixels>,
}

pub struct Icons {
    images: Images,
    worker: Option<Worker>,
    live: HashMap<Arc<str>, Cached>,
    completed: VecDeque<Arc<str>>,
    changed: bool,
    recording: Catalog,
    recorded: HashMap<String, i32>,
}

impl Icons {
    pub fn new(list: HWND) -> Self {
        Self {
            images: Images::new(list),
            worker: Worker::start().ok(),
            live: HashMap::new(),
            completed: VecDeque::new(),
            changed: false,
            recording: Catalog::new(),
            recorded: HashMap::new(),
        }
    }

    pub fn rescale(&mut self, list: HWND) {
        if !self.images.rescale(list) {
            return;
        }
        for item in self.live.values_mut() {
            item.index = None;
        }
        self.recorded.clear();
    }

    fn collect(&mut self) {
        let Some(worker) = &self.worker else { return };
        for (key, pixels) in worker.ready.try_iter() {
            if let Some(item) = self.live.get_mut(&key) {
                self.changed |= pixels.is_some();
                item.pixels = pixels;
                self.completed.push_back(key);
            }
        }
    }

    pub fn poll(&mut self) -> bool {
        self.collect();
        std::mem::take(&mut self.changed)
    }

    pub fn index(&mut self, path: Option<&str>, app_id: Option<&str>) -> i32 {
        self.collect();
        let path = path.filter(|path| source::candidate(path));
        let Some(key) = key(path, app_id) else {
            return self.images.fallback;
        };
        if let Some(item) = self.live.get_mut(key.as_ref()) {
            if let Some(pixels) = &item.pixels {
                return *item.index.get_or_insert_with(|| self.images.insert(pixels));
            }
            return self.images.fallback;
        }
        let Some(worker) = &self.worker else {
            return self.images.fallback;
        };
        if key.len() > 4096 || key.contains('\0') {
            return self.images.fallback;
        }
        if self.live.len() == LIMIT {
            let Some(old) = self.completed.pop_front() else {
                return self.images.fallback;
            };
            if let Some(index) = self.live.remove(&old).and_then(|item| item.index) {
                self.images.release(index);
            }
        }
        let executable = app_id.filter(|id| !id.is_empty()).and(path).map(Box::from);
        let key = Arc::<str>::from(key.as_ref());
        let request = Request {
            key: key.clone(),
            executable,
        };
        if worker.send.try_send(request).is_ok() {
            self.live.insert(key, Cached::default());
        }
        self.images.fallback
    }

    pub fn catalog(&mut self) -> Catalog {
        self.collect();
        self.live
            .iter()
            .filter_map(|(key, item)| item.pixels.as_ref().map(|p| (key.to_string(), p.clone())))
            .collect()
    }

    pub fn recording(&self) -> &Catalog {
        &self.recording
    }

    pub fn set_recording(&mut self, data: Option<Catalog>) {
        for (_, index) in self.recorded.drain() {
            self.images.release(index);
        }
        self.recording = data.unwrap_or_default();
    }

    pub fn recorded_index(&mut self, path: Option<&str>, app_id: Option<&str>) -> i32 {
        let Some(key) = key(path, app_id) else {
            return self.images.fallback;
        };
        if let Some(index) = self.recorded.get(key.as_ref()) {
            return *index;
        }
        let Some(pixels) = self.recording.get(key.as_ref()) else {
            return self.images.fallback;
        };
        let index = self.images.insert(pixels);
        self.recorded.insert(key.into_owned(), index);
        index
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_replay_recycles_only_recorded_slots() {
        let mut icons = Icons::new(null_mut());
        let path = r"\\remote\recorded.exe";
        let app = "recorded_id!App";
        let pixels = Arc::<[u8]>::from([255; 1024]);
        let mut data = Catalog::new();
        data.insert(path.into(), pixels.clone());
        data.insert(icon_store::key(None, Some(app)).unwrap(), pixels.clone());
        icons.set_recording(Some(data));
        let first = icons.recorded_index(Some(path), Some(app));
        let second = icons.recorded_index(Some(path), None);
        assert_ne!(first, icons.images.fallback);
        assert_ne!(second, icons.images.fallback);
        assert_ne!(first, second);
        assert_eq!(icons.recorded_index(None, Some(app)), first);
        assert_eq!(icons.recording().get(path), Some(&pixels));
        assert!(icons.live.is_empty());
        assert!(icons.catalog().is_empty());

        icons.set_recording(None);
        assert_eq!(
            icons.recorded_index(Some(path), None),
            icons.images.fallback
        );
        icons.set_recording(Some(Catalog::from([(path.into(), pixels)])));
        assert!([first, second].contains(&icons.recorded_index(Some(path), None)));
    }
}
