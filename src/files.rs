use crate::{
    Event, Window, invalidate,
    recording::{self, Capture},
    with_window,
};
use std::{ffi::OsString, io, os::windows::ffi::OsStringExt, path::PathBuf, thread};
use windows_sys::{
    Win32::{Foundation::HWND, UI::Controls::Dialogs::*},
    core::w,
};

impl Window {
    fn capture(&mut self) -> Capture {
        let history = &self.view.history;
        let icons = if history.file().is_some() {
            self.icons.recording().clone()
        } else {
            self.icons.catalog()
        };
        Capture {
            frames: history.frames().iter().cloned().collect(),
            icons,
        }
    }

    pub(super) fn transfer(&mut self, path: PathBuf, capture: Option<Capture>) {
        let title = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let sender = self.sender.clone();
        let saving = capture.is_some();
        let task = thread::Builder::new()
            .name("Recording I/O".into())
            .spawn(move || {
                let event = match capture {
                    Some(data) => {
                        Event::Saved(recording::save(&path, &data.frames, &data.icons), title)
                    }
                    None => Event::Loaded(recording::load(&path), title),
                };
                sender.send(event);
            });
        match task {
            Ok(worker) => {
                self.file_thread = Some(worker);
                self.view.busy = true;
                self.view.status = if saving {
                    "Saving history..."
                } else {
                    "Opening recording..."
                }
                .into();
            }
            Err(e) => self.view.status = format!("Could not start recording I/O: {e}"),
        }
        self.buttons();
    }
}

fn select_path(owner: HWND, save: bool) -> io::Result<Option<PathBuf>> {
    let mut path = vec![0u16; 32768];
    let mut options = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: w!("Taskline recording (*.taskline)\0*.taskline\0"),
        lpstrDefExt: w!("taskline"),
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: path.len() as u32,
        Flags: OFN_EXPLORER
            | OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY
            | if save {
                OFN_OVERWRITEPROMPT
            } else {
                OFN_FILEMUSTEXIST
            },
        ..Default::default()
    };
    // SAFETY: the path buffer and both static strings outlive the modal call.
    unsafe {
        let ok = if save {
            GetSaveFileNameW(&mut options)
        } else {
            GetOpenFileNameW(&mut options)
        };
        if ok == 0 {
            return match CommDlgExtendedError() {
                0 => Ok(None),
                code => Err(io::Error::other(format!("File dialog failed ({code:#x})"))),
            };
        }
    }
    let end = path.iter().position(|&ch| ch == 0).unwrap_or(path.len());
    Ok(Some(OsString::from_wide(&path[..end]).into()))
}

pub fn choose(hwnd: HWND, save: bool) {
    // Freeze the capture before the dialog's nested message loop can advance the live ring.
    let Some(capture) = with_window(|w| {
        if w.view.busy || save && w.view.history.current().is_none() {
            return None;
        }
        Some(save.then(|| w.capture()))
    })
    .flatten() else {
        return;
    };
    match select_path(hwnd, save) {
        Ok(Some(path)) => {
            with_window(|w| w.transfer(path, capture));
        }
        Ok(None) => return,
        Err(e) => {
            with_window(|w| w.view.status = e.to_string());
        }
    }
    invalidate(hwnd);
}
