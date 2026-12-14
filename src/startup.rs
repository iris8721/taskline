use crate::{
    report::{Cell, Column, Key, Report, Row},
    search::Query,
    shell::wide,
};
use std::{
    ffi::OsString,
    fmt, fs, io,
    os::windows::{ffi::OsStringExt, fs::MetadataExt},
    path::PathBuf,
    ptr::{null, null_mut},
    slice,
    sync::Arc,
};
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, FILETIME,
        },
        System::{Com::CoTaskMemFree, Registry::*, SystemInformation::GetSystemTimeAsFileTime},
        UI::Shell::{
            FOLDERID_CommonStartup, FOLDERID_Startup, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath,
        },
    },
    core::GUID,
};

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const EXPLORER: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer";
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";
const READ: u32 = KEY_QUERY_VALUE | KEY_WOW64_64KEY;
const WRITE: u32 = READ | KEY_SET_VALUE;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    UserRun,
    MachineRun,
    MachineRun32,
    UserFolder,
    CommonFolder,
}

impl Source {
    fn root(self) -> HKEY {
        match self {
            Self::UserRun | Self::UserFolder => HKEY_CURRENT_USER,
            _ => HKEY_LOCAL_MACHINE,
        }
    }

    fn scope(self) -> &'static str {
        match self {
            Self::UserRun | Self::UserFolder => "Current user",
            _ => "All users",
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::UserRun | Self::MachineRun => "Run",
            Self::MachineRun32 => "Run32",
            Self::UserFolder | Self::CommonFolder => "Startup folder",
        }
    }

    fn approvals(self) -> String {
        let subkey = match self {
            Self::UserFolder | Self::CommonFolder => "StartupFolder",
            _ => self.kind(),
        };
        format!(r"{APPROVED}\{subkey}")
    }

    fn run(self) -> io::Result<Registry> {
        let view = if self == Self::MachineRun32 {
            KEY_WOW64_32KEY
        } else {
            KEY_WOW64_64KEY
        };
        Registry::open(self.root(), RUN, KEY_QUERY_VALUE | view)
    }

    fn folder(self) -> Option<&'static GUID> {
        match self {
            Self::UserFolder => Some(&FOLDERID_Startup),
            Self::CommonFolder => Some(&FOLDERID_CommonStartup),
            _ => None,
        }
    }

    fn key(self, name: &str) -> String {
        format!("{}:{}:{name}", self.scope(), self.kind())
    }
}

struct Registry(HKEY);

impl Drop for Registry {
    fn drop(&mut self) {
        // SAFETY: this owns a non-predefined registry handle from open or create.
        unsafe { RegCloseKey(self.0) };
    }
}

fn check(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

impl Registry {
    fn open(root: HKEY, path: &str, access: u32) -> io::Result<Self> {
        let mut key = null_mut();
        // SAFETY: the path is terminated and key is a writable handle slot.
        check(unsafe { RegOpenKeyExW(root, wide(path).as_ptr(), 0, access, &mut key) })?;
        Ok(Self(key))
    }

    fn create_approvals(source: Source) -> io::Result<Self> {
        let mut key = null_mut();
        // SAFETY: only the fixed Explorer approval subkey can be created, with inherited ACLs.
        check(unsafe {
            RegCreateKeyExW(
                source.root(),
                wide(&source.approvals()).as_ptr(),
                0,
                null(),
                REG_OPTION_NON_VOLATILE,
                WRITE,
                null(),
                &mut key,
                null_mut(),
            )
        })?;
        Ok(Self(key))
    }

    fn approval(&self, name: &str) -> io::Result<Approval> {
        let mut value = [0; 12];
        let mut len = value.len() as u32;
        let mut kind = 0;
        // SAFETY: the terminated name and output buffer are valid for the given byte count.
        let result = unsafe {
            RegQueryValueExW(
                self.0,
                wide(name).as_ptr(),
                null(),
                &mut kind,
                value.as_mut_ptr(),
                &mut len,
            )
        };
        match result {
            ERROR_FILE_NOT_FOUND => Ok(Approval::Absent),
            ERROR_SUCCESS if kind == REG_BINARY && len == 12 => Ok(Approval::Record(value)),
            ERROR_SUCCESS | ERROR_MORE_DATA => Ok(Approval::Unknown),
            code => Err(io::Error::from_raw_os_error(code as i32)),
        }
    }

    fn command(&self, name: &str) -> io::Result<(String, Identity)> {
        let mut data = [0u16; 32768];
        let mut len = size_of_val(&data) as u32;
        let mut kind = 0;
        // SAFETY: the terminated name and writable UTF-16 buffer outlive the query.
        check(unsafe {
            RegQueryValueExW(
                self.0,
                wide(name).as_ptr(),
                null(),
                &mut kind,
                data.as_mut_ptr().cast(),
                &mut len,
            )
        })?;
        run_command(kind, &data, len).ok_or_else(changed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Approval {
    Absent,
    Record([u8; 12]),
    Unknown,
}

impl Approval {
    fn enabled(self) -> Option<bool> {
        match self {
            Self::Absent => Some(true),
            Self::Record([2 | 6, 0, 0, 0, ..]) => Some(true),
            Self::Record([3 | 7, 0, 0, 0, ..]) => Some(false),
            _ => None,
        }
    }

    fn change(self, index: usize, now: u64) -> Option<[u8; 12]> {
        let enabled = self.enabled()?;
        if index != usize::from(enabled) {
            return None;
        }
        // Explorer stores a DWORD state and the FILETIME of the last disable.
        let mut value = [0; 12];
        value[0] = match self {
            Self::Record(old) => old[0] ^ 1,
            _ => 3,
        };
        if enabled {
            value[4..].copy_from_slice(&now.to_le_bytes());
        }
        Some(value)
    }
}

struct Approvals {
    key: Option<Registry>,
    writable: bool,
    missing: bool,
}

impl Approvals {
    fn read(source: Source) -> Self {
        let path = source.approvals();
        let root = source.root();
        match Registry::open(root, &path, WRITE) {
            Ok(key) => Self {
                key: Some(key),
                writable: true,
                missing: false,
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let access = KEY_CREATE_SUB_KEY | KEY_WOW64_64KEY;
                let writable = Registry::open(root, APPROVED, access)
                    .or_else(|e| {
                        if e.kind() == io::ErrorKind::NotFound {
                            Registry::open(root, EXPLORER, access)
                        } else {
                            Err(e)
                        }
                    })
                    .is_ok();
                Self {
                    key: None,
                    writable,
                    missing: true,
                }
            }
            Err(_) => Self {
                key: Registry::open(root, &path, READ).ok(),
                writable: false,
                missing: false,
            },
        }
    }

    fn state(&self, name: &str) -> Approval {
        if self.missing {
            return Approval::Absent;
        }
        self.key
            .as_ref()
            .and_then(|k| k.approval(name).ok())
            .unwrap_or(Approval::Unknown)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Identity {
    Run(u32),
    File {
        created: u64,
        modified: u64,
        bytes: u64,
    },
}

impl Identity {
    fn file(m: &fs::Metadata) -> Option<Self> {
        m.is_file().then(|| Self::File {
            created: m.creation_time(),
            modified: m.last_write_time(),
            bytes: m.file_size(),
        })
    }
}

fn run_command(kind: u32, data: &[u16], len: u32) -> Option<(String, Identity)> {
    if !matches!(kind, REG_SZ | REG_EXPAND_SZ) || !len.is_multiple_of(2) {
        return None;
    }
    let data = data.get(..len as usize / 2)?;
    let data = data.strip_suffix(&[0]).unwrap_or(data);
    if data.is_empty() || data.contains(&0) {
        return None;
    }
    Some((String::from_utf16(data).ok()?, Identity::Run(kind)))
}

fn known_folder(id: &GUID) -> io::Result<PathBuf> {
    let mut ptr = null_mut();
    // SAFETY: the shell allocates a terminated path on success; the returned
    // allocation must be freed even on failure. No creation flag is requested.
    unsafe {
        let hr = SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as u32, null_mut(), &mut ptr);
        let result = if hr < 0 {
            Err(io::Error::other(format!(
                "Cannot locate startup folder ({hr:#x})"
            )))
        } else {
            let mut len = 0;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            Ok(PathBuf::from(OsString::from_wide(slice::from_raw_parts(
                ptr, len,
            ))))
        };
        CoTaskMemFree(ptr.cast());
        result
    }
}

#[derive(Clone, PartialEq)]
pub struct Entry {
    pub id: String,
    pub name: String,
    source: Source,
    command: Arc<str>,
    identity: Identity,
    approval: Approval,
    writable: bool,
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} ({}, {})",
            self.name,
            self.source.scope(),
            self.source.kind()
        )
    }
}

fn changed() -> io::Error {
    io::Error::other("Startup item changed; refresh and try again")
}

impl Entry {
    pub fn icon_path(&self) -> Option<String> {
        crate::process::startup_icon_path(&self.command, self.source.folder().is_some())
    }

    pub fn actions(&self) -> Vec<(&'static str, bool)> {
        let state = self.approval.enabled();
        vec![
            ("Enable", self.writable && state == Some(false)),
            ("Disable", self.writable && state == Some(true)),
        ]
    }

    fn revalidate(&self) -> io::Result<()> {
        if self.id != self.source.key(&self.name) {
            return Err(changed());
        }
        if let Some(folder) = self.source.folder() {
            let path = known_folder(folder)?.join(&self.name);
            if path.to_str() != Some(&self.command)
                || Identity::file(&fs::symlink_metadata(path)?) != Some(self.identity)
            {
                return Err(changed());
            }
        } else {
            let (command, identity) = self.source.run()?.command(&self.name)?;
            if self.command.as_ref() != command || identity != self.identity {
                return Err(changed());
            }
        }
        Ok(())
    }

    pub fn apply(&self, index: usize) -> io::Result<()> {
        if !self.writable {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut now = FILETIME::default();
        // SAFETY: now is a writable FILETIME.
        unsafe { GetSystemTimeAsFileTime(&mut now) };
        let stamp = u64::from(now.dwHighDateTime) << 32 | u64::from(now.dwLowDateTime);
        let value = self.approval.change(index, stamp).ok_or_else(changed)?;
        self.revalidate()?;
        let approvals = match Registry::open(self.source.root(), &self.source.approvals(), WRITE) {
            Err(e) if e.kind() == io::ErrorKind::NotFound && self.approval == Approval::Absent => {
                Registry::create_approvals(self.source)?
            }
            result => result?,
        };
        if approvals.approval(&self.name)? != self.approval {
            return Err(changed());
        }
        // SAFETY: this handle targets only StartupApproved. The terminated name
        // and 12-byte state live through the synchronous registry write.
        check(unsafe {
            RegSetValueExW(
                approvals.0,
                wide(&self.name).as_ptr(),
                0,
                REG_BINARY,
                value.as_ptr(),
                value.len() as u32,
            )
        })
    }
}

fn collect(source: Source, entries: &mut Vec<Entry>) -> io::Result<()> {
    let approvals = Approvals::read(source);
    let mut add = |name: String, command: String, identity| {
        entries.push(Entry {
            id: source.key(&name),
            approval: approvals.state(&name),
            writable: approvals.writable,
            source,
            name,
            command: command.into(),
            identity,
        });
    };
    if let Some(folder) = source.folder() {
        for item in fs::read_dir(known_folder(folder)?)? {
            let item = item?;
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            if name.eq_ignore_ascii_case("desktop.ini") {
                continue;
            }
            let Some(identity) = item.metadata().ok().as_ref().and_then(Identity::file) else {
                continue;
            };
            if let Ok(path) = item.path().into_os_string().into_string() {
                add(name, path, identity);
            }
        }
    } else {
        let key = source.run()?;
        let mut name = [0u16; 16384];
        let mut data = [0u16; 32768];
        for index in 0.. {
            let mut chars = name.len() as u32;
            let mut len = size_of_val(&data) as u32;
            let mut kind = 0;
            // SAFETY: name capacity is in UTF-16 units; data capacity is in bytes.
            let code = unsafe {
                RegEnumValueW(
                    key.0,
                    index,
                    name.as_mut_ptr(),
                    &mut chars,
                    null(),
                    &mut kind,
                    data.as_mut_ptr().cast(),
                    &mut len,
                )
            };
            match code {
                ERROR_NO_MORE_ITEMS => break,
                ERROR_MORE_DATA => continue,
                _ => check(code)?,
            }
            let name = &name[..chars as usize];
            if !name.is_empty()
                && !name.contains(&0)
                && let Some((command, identity)) = run_command(kind, &data, len)
                && let Ok(name) = String::from_utf16(name)
            {
                add(name, command, identity);
            }
        }
    }
    Ok(())
}

fn has_wow64() -> bool {
    #[cfg(target_pointer_width = "64")]
    {
        true
    }
    #[cfg(target_pointer_width = "32")]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, IsWow64Process};
        let mut wow64 = 0;
        // SAFETY: the process pseudo-handle is valid and wow64 is writable.
        unsafe { IsWow64Process(GetCurrentProcess(), &mut wow64) != 0 && wow64 != 0 }
    }
}

pub fn list() -> io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for source in [
        Source::UserRun,
        Source::MachineRun,
        Source::MachineRun32,
        Source::UserFolder,
        Source::CommonFolder,
    ] {
        if source == Source::MachineRun32 && !has_wow64() {
            continue;
        }
        if let Err(e) = collect(source, &mut entries)
            && !matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            )
        {
            return Err(e);
        }
    }
    Ok(entries)
}

pub fn report(entries: &[Entry], q: &Query) -> Report {
    const COLUMNS: &[Column] = &[
        Column::text("Name", 230),
        Column::text("Status", 95),
        Column::text("Type", 135),
        Column::text("User", 135),
        Column::text("Command or path", 590),
    ];
    let rows = entries
        .iter()
        .filter_map(|e| {
            let status = match e.approval.enabled() {
                Some(true) => "Enabled",
                Some(false) => "Disabled",
                None => "Unknown",
            };
            let kind = e.source.kind();
            let scope = e.source.scope();
            q.matches(&[
                ("name", &e.name),
                ("status", status),
                ("type", kind),
                ("user", scope),
                ("path", &e.command),
                ("command", &e.command),
            ])
            .then(|| {
                Row::new(
                    Key::Startup(e.id.clone()),
                    vec![
                        e.name.as_str().into(),
                        status.into(),
                        kind.into(),
                        scope.into(),
                        Cell::Text(e.command.clone()),
                    ],
                )
            })
        })
        .collect();
    Report {
        columns: COLUMNS,
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_changes_preserve_the_state_family_and_clear_the_disable_time() {
        let now = 0x1234_5678_90ab_cdef;
        for base in [2, 6] {
            let mut original = [0; 12];
            original[0] = base;
            let disabled = Approval::Record(original).change(1, now).unwrap();
            assert_eq!(&disabled[..4], &[base + 1, 0, 0, 0]);
            assert_eq!(&disabled[4..], &now.to_le_bytes());
            assert_eq!(Approval::Record(disabled).change(0, now), Some(original));
            assert_eq!(Approval::Record(disabled).change(1, now), None);
        }
        assert_eq!(Approval::Absent.change(1, now).unwrap()[0], 3);
        assert_eq!(Approval::Record([2; 12]).change(1, now), None);
        assert_eq!(Approval::Unknown.change(0, now), None);
    }

    #[test]
    fn registry_identity_distinguishes_type_and_rejects_truncated_or_hidden_commands() {
        let data = [65, 0, 66];
        let (text, kind) = run_command(REG_EXPAND_SZ, &data, 4).unwrap();
        assert_eq!(text, "A");
        assert!(kind != run_command(REG_SZ, &data, 4).unwrap().1);
        assert!(run_command(REG_SZ, &data, 3).is_none());
        assert!(run_command(REG_SZ, &data, 6).is_none());
        assert!(run_command(REG_BINARY, &data, 4).is_none());
    }

    #[test]
    fn same_name_in_different_sources_remains_distinct_and_filterable() {
        let rows: Vec<_> = [Source::UserRun, Source::MachineRun, Source::MachineRun32]
            .into_iter()
            .map(|source| Entry {
                id: source.key("Updater"),
                name: "Updater".into(),
                source,
                command: r"C:\Tools\setup.exe".into(),
                identity: Identity::Run(REG_SZ),
                approval: Approval::Absent,
                writable: source == Source::UserRun,
            })
            .collect();
        let filtered = report(
            &rows,
            &Query::parse("status:enabled user:all type:run32 path:tools"),
        );
        assert_eq!(filtered.rows.len(), 1);
        assert_eq!(filtered.rows[0].key, Key::Startup(rows[2].id.clone()));
        assert_ne!(rows[0].id, rows[1].id);
        assert_ne!(rows[0].to_string(), rows[1].to_string());
        assert_ne!(rows[1].to_string(), rows[2].to_string());
        assert!(!rows[1].actions().iter().any(|(_, enabled)| *enabled));
    }

    #[test]
    fn local_startup_inventory_has_distinct_keys() {
        let entries = list().unwrap();
        let ids: std::collections::HashSet<_> = entries.iter().map(|e| &e.id).collect();
        assert_eq!(ids.len(), entries.len());
    }
}
