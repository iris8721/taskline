use crate::{
    report::{Cell, Column, Key, Report, Row},
    search::Query,
    shell::wide,
};
use std::{
    io,
    mem::MaybeUninit,
    ptr::null,
    slice,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{Foundation::ERROR_MORE_DATA, System::Services::*};

#[derive(Clone, PartialEq)]
pub struct Entry {
    pub id: String,
    pub name: String,
    state: u32,
    pid: Option<u32>,
    config: Option<Config>,
    description: Option<Arc<str>>,
    allowed: [bool; 3],
}

#[derive(Clone, PartialEq)]
struct Config {
    startup: u32,
    delayed: bool,
    protected: bool,
    command: Arc<str>,
    user: Arc<str>,
}

impl Config {
    fn label(&self) -> &'static str {
        match self.startup {
            SERVICE_AUTO_START if self.delayed => "Automatic (delayed)",
            SERVICE_AUTO_START => "Automatic",
            SERVICE_DEMAND_START => "Manual",
            SERVICE_DISABLED => "Disabled",
            SERVICE_BOOT_START => "Boot",
            SERVICE_SYSTEM_START => "System",
            _ => "Unknown",
        }
    }
}

fn state_name(state: u32) -> &'static str {
    match state {
        SERVICE_RUNNING => "Running",
        SERVICE_STOPPED => "Stopped",
        SERVICE_PAUSED => "Paused",
        SERVICE_PAUSE_PENDING => "Pausing",
        SERVICE_CONTINUE_PENDING => "Resuming",
        SERVICE_START_PENDING => "Starting",
        SERVICE_STOP_PENDING => "Stopping",
        _ => "Unknown",
    }
}

fn pid(s: &SERVICE_STATUS_PROCESS) -> Option<u32> {
    (matches!(
        s.dwCurrentState,
        SERVICE_RUNNING | SERVICE_PAUSED | SERVICE_PAUSE_PENDING | SERVICE_CONTINUE_PENDING
    ) && s.dwProcessId != 0)
        .then_some(s.dwProcessId)
}

const QUERY: u32 = SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS;
const ACTIONS: [(&str, u32); 3] = [
    ("Start", SERVICE_START),
    ("Stop", SERVICE_STOP),
    ("Restart", SERVICE_STOP | SERVICE_START),
];

fn capabilities(s: &SERVICE_STATUS_PROCESS, config: &Config) -> [bool; 3] {
    if config.protected || s.dwServiceFlags & SERVICE_RUNS_IN_SYSTEM_PROCESS != 0 {
        return [false; 3];
    }
    let start = matches!(config.startup, SERVICE_AUTO_START | SERVICE_DEMAND_START);
    let stop = matches!(s.dwCurrentState, SERVICE_RUNNING | SERVICE_PAUSED)
        && s.dwControlsAccepted & SERVICE_ACCEPT_STOP != 0;
    [
        start && s.dwCurrentState == SERVICE_STOPPED,
        stop,
        stop && start,
    ]
}

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: each successful SCM or service open transfers one handle.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn checked(success: i32) -> io::Result<()> {
    if success == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

// SAFETY: the caller must retain the SCM buffer containing this terminated string.
unsafe fn text(p: *const u16) -> io::Result<String> {
    if p.is_null() {
        return Ok(String::new());
    }
    // SAFETY: the non-null string is terminated within the live SCM buffer.
    unsafe {
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16(slice::from_raw_parts(p, len))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

impl Handle {
    fn new(handle: SC_HANDLE) -> io::Result<Self> {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }

    fn manager(access: u32) -> io::Result<Self> {
        // SAFETY: null names select the local active service database.
        Self::new(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_CONNECT | access) })
    }

    fn status(&self) -> io::Result<SERVICE_STATUS_PROCESS> {
        let mut s = SERVICE_STATUS_PROCESS::default();
        // SAFETY: the output matches the requested status class and size.
        checked(unsafe {
            QueryServiceStatusEx(
                self.0,
                SC_STATUS_PROCESS_INFO,
                (&raw mut s).cast(),
                size_of_val(&s) as u32,
                &mut 0,
            )
        })?;
        Ok(s)
    }

    fn config(&self) -> io::Result<Config> {
        let mut buf = MaybeUninit::<[u64; 1024]>::uninit();
        let mut delayed = SERVICE_DELAYED_AUTO_START_INFO::default();
        let mut launch = SERVICE_LAUNCH_PROTECTED_INFO::default();
        // SAFETY: 8 KiB is the SCM config limit. The aligned buffer and its strings
        // remain live until copied; each optional query uses its matching output type.
        unsafe {
            let ptr = buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
            checked(QueryServiceConfigW(
                self.0,
                ptr,
                size_of_val(&buf) as u32,
                &mut 0,
            ))?;
            let c = &*ptr;
            let protected = QueryServiceConfig2W(
                self.0,
                SERVICE_CONFIG_LAUNCH_PROTECTED,
                (&raw mut launch).cast(),
                size_of_val(&launch) as u32,
                &mut 0,
            ) == 0
                || launch.dwLaunchProtected != SERVICE_LAUNCH_PROTECTED_NONE;
            Ok(Config {
                startup: c.dwStartType,
                delayed: c.dwStartType == SERVICE_AUTO_START
                    && QueryServiceConfig2W(
                        self.0,
                        SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
                        (&raw mut delayed).cast(),
                        size_of_val(&delayed) as u32,
                        &mut 0,
                    ) != 0
                    && delayed.fDelayedAutostart != 0,
                protected,
                command: text(c.lpBinaryPathName)?.into(),
                user: text(c.lpServiceStartName)?.into(),
            })
        }
    }

    fn description(&self) -> Option<Arc<str>> {
        let mut buf = MaybeUninit::<[u64; 1024]>::uninit();
        // SAFETY: on success the aligned buffer contains a SERVICE_DESCRIPTIONW
        // and its optional terminated string, copied before dropping the buffer.
        unsafe {
            let ptr = buf.as_mut_ptr().cast::<SERVICE_DESCRIPTIONW>();
            if QueryServiceConfig2W(
                self.0,
                SERVICE_CONFIG_DESCRIPTION,
                ptr.cast(),
                size_of_val(&buf) as u32,
                &mut 0,
            ) == 0
            {
                return None;
            }
            let description = text((*ptr).lpDescription).ok()?;
            (!description.is_empty()).then(|| description.into())
        }
    }

    fn wait(&self, target: u32) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let s = self.status()?;
            if reached(&s, target)? {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("Service is still {}", state_name(s.dwCurrentState)),
                ));
            }
            let pause = Duration::from_millis((s.dwWaitHint / 10).clamp(100, 500).into());
            thread::sleep(pause.min(remaining));
        }
    }
}

fn reached(s: &SERVICE_STATUS_PROCESS, target: u32) -> io::Result<bool> {
    if s.dwCurrentState == target {
        return Ok(true);
    }
    if target == SERVICE_RUNNING && s.dwCurrentState == SERVICE_STOPPED {
        return Err(if s.dwWin32ExitCode != 0 {
            io::Error::from_raw_os_error(s.dwWin32ExitCode as i32)
        } else {
            io::Error::other("Service stopped during startup")
        });
    }
    Ok(false)
}

impl Entry {
    pub fn actions(&self) -> Vec<(&'static str, bool)> {
        ACTIONS
            .iter()
            .zip(self.allowed)
            .map(|(&(label, _), allowed)| (label, allowed))
            .collect()
    }

    pub fn apply(&self, index: usize) -> io::Result<()> {
        if self.allowed.get(index) != Some(&true) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unavailable service action",
            ));
        }
        let access = ACTIONS[index].1;
        let manager = Handle::manager(0)?;
        // SAFETY: the manager and terminated name are live during the open.
        let service = Handle::new(unsafe {
            OpenServiceW(manager.0, wide(&self.id).as_ptr(), QUERY | access)
        })?;
        let config = service.config()?;
        let status = service.status()?;
        if self.config.as_ref() != Some(&config)
            || self.state != status.dwCurrentState
            || self.pid != pid(&status)
            || !capabilities(&status, &config)[index]
        {
            return Err(io::Error::other("Service changed; refresh and try again"));
        }
        if access & SERVICE_STOP != 0 {
            // SAFETY: this handle has stop access and the status output is writable.
            checked(unsafe {
                ControlService(
                    service.0,
                    SERVICE_CONTROL_STOP,
                    &mut SERVICE_STATUS::default(),
                )
            })?;
            service.wait(SERVICE_STOPPED)?;
            if access & SERVICE_START != 0 && service.config()? != config {
                return Err(io::Error::other(
                    "Service configuration changed during restart",
                ));
            }
        }
        if access & SERVICE_START != 0 {
            // SAFETY: the handle has start access; no extra arguments are supplied.
            checked(unsafe { StartServiceW(service.0, 0, null()) })?;
            service.wait(SERVICE_RUNNING)?;
        }
        Ok(())
    }
}

pub fn list() -> io::Result<Vec<Entry>> {
    let manager = Handle::manager(SC_MANAGER_ENUMERATE_SERVICE)?;
    let mut entries = Vec::new();
    let mut resume = 0;
    const PAGE: usize = 256 * 1024;
    let mut page = Vec::<u64>::with_capacity(PAGE / size_of::<u64>());
    loop {
        let mut count = 0;
        // SAFETY: the allocated page is aligned and writable for the full SCM page size.
        let done = unsafe {
            EnumServicesStatusExW(
                manager.0,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_STATE_ALL,
                page.as_mut_ptr().cast(),
                PAGE as u32,
                &mut 0,
                &mut count,
                &mut resume,
                null(),
            )
        } != 0;
        if !done {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_MORE_DATA as i32) || count == 0 {
                return Err(err);
            }
        }
        // SAFETY: both success and ERROR_MORE_DATA return count complete records;
        // the next page isn't requested until their names have been copied.
        let records = unsafe {
            slice::from_raw_parts(
                page.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(),
                count as usize,
            )
        };
        entries.reserve(records.len());
        for record in records {
            // SAFETY: the record's terminated names are owned by the current page.
            let (id, name) = unsafe { (text(record.lpServiceName), text(record.lpDisplayName)) };
            let Ok(id) = id else {
                continue;
            };
            let name = name.unwrap_or_else(|_| id.clone());
            let open = |access| {
                // SAFETY: the current page holds the terminated service name for every open.
                Handle::new(unsafe { OpenServiceW(manager.0, record.lpServiceName, access) })
            };
            let status = &record.ServiceStatusProcess;
            let service = open(SERVICE_QUERY_CONFIG).ok();
            let config = service.as_ref().and_then(|s| s.config().ok());
            let description = service.as_ref().and_then(Handle::description);
            let mut allowed = config
                .as_ref()
                .map_or([false; 3], |c| capabilities(status, c));
            allowed[0] = allowed[0] && open(QUERY | SERVICE_START).is_ok();
            allowed[1] = allowed[1] && open(QUERY | SERVICE_STOP).is_ok();
            allowed[2] =
                allowed[2] && allowed[1] && open(QUERY | SERVICE_STOP | SERVICE_START).is_ok();
            entries.push(Entry {
                id,
                name,
                state: status.dwCurrentState,
                pid: pid(status),
                config,
                description,
                allowed,
            });
        }
        if done {
            return Ok(entries);
        }
    }
}

pub fn report(entries: &[Entry], q: &Query) -> Report {
    let rows = entries
        .iter()
        .filter_map(|e| {
            let state = state_name(e.state);
            let c = e.config.as_ref();
            let startup = c.map(Config::label);
            let command = c.map(|c| &c.command);
            let user = c.map(|c| &c.user);
            if !q.is_empty()
                && !q.matches(&[
                    ("name", &e.name),
                    ("name", &e.id),
                    ("service", &e.id),
                    ("service", &e.name),
                    ("description", e.description.as_deref().unwrap_or_default()),
                    ("status", state),
                    ("type", startup.unwrap_or_default()),
                    ("user", user.map_or("", AsRef::as_ref)),
                    ("path", command.map_or("", AsRef::as_ref)),
                    ("command", command.map_or("", AsRef::as_ref)),
                    ("pid", &e.pid.map(|id| id.to_string()).unwrap_or_default()),
                ])
            {
                return None;
            }
            let cell = |s: Option<&Arc<str>>| {
                s.filter(|s| !s.is_empty())
                    .map_or(Cell::Missing, |s| Cell::Text(s.clone()))
            };
            Some(Row::new(
                Key::Service(e.id.clone()),
                vec![
                    e.name.as_str().into(),
                    e.pid.map_or(Cell::Missing, |n| Cell::Count(n.into())),
                    state.into(),
                    startup.map_or(Cell::Missing, Cell::from),
                    e.id.as_str().into(),
                    cell(e.description.as_ref()),
                    cell(user),
                    cell(command),
                ],
            ))
        })
        .collect();
    const COLUMNS: &[Column] = &[
        Column::text("Name", 235),
        Column::number("PID", 68),
        Column::text("Status", 90),
        Column::text("Startup type", 155),
        Column::text("Service", 145),
        Column::text("Description", 370),
        Column::text("User", 165),
        Column::text("Command", 390),
    ];
    Report {
        columns: COLUMNS,
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_requires_both_stop_acceptance_and_a_startable_service() {
        let mut s = SERVICE_STATUS_PROCESS {
            dwCurrentState: SERVICE_RUNNING,
            dwControlsAccepted: SERVICE_ACCEPT_STOP,
            ..Default::default()
        };
        let mut c = Config {
            startup: SERVICE_AUTO_START,
            delayed: false,
            protected: false,
            command: "test".into(),
            user: "local".into(),
        };
        assert_eq!(capabilities(&s, &c), [false, true, true]);
        c.startup = SERVICE_DISABLED;
        assert_eq!(capabilities(&s, &c), [false, true, false]);
        c.startup = SERVICE_DEMAND_START;
        s.dwControlsAccepted = 0;
        assert_eq!(capabilities(&s, &c), [false; 3]);
        s.dwCurrentState = SERVICE_STOP_PENDING;
        assert_eq!(capabilities(&s, &c), [false; 3]);
        s.dwCurrentState = SERVICE_STOPPED;
        assert_eq!(capabilities(&s, &c), [true, false, false]);
        c.protected = true;
        assert_eq!(capabilities(&s, &c), [false; 3]);
    }

    #[test]
    fn pending_pid_is_not_a_live_identity_and_failed_start_returns_the_service_error() {
        let mut s = SERVICE_STATUS_PROCESS {
            dwProcessId: 42,
            dwCurrentState: SERVICE_START_PENDING,
            ..Default::default()
        };
        assert_eq!(pid(&s), None);
        assert!(!reached(&s, SERVICE_RUNNING).unwrap());
        s.dwCurrentState = SERVICE_STOPPED;
        s.dwWin32ExitCode = 5;
        assert_eq!(
            reached(&s, SERVICE_RUNNING).unwrap_err().raw_os_error(),
            Some(5)
        );
        assert!(reached(&s, SERVICE_STOPPED).unwrap());
    }

    #[test]
    fn malformed_service_names_cannot_alias_the_replacement_character() {
        let invalid = [0xd800, 0];
        let valid = [0xfffd, 0];
        // SAFETY: both buffers remain live and terminated throughout decoding.
        unsafe {
            assert!(text(invalid.as_ptr()).is_err());
            assert_eq!(text(valid.as_ptr()).unwrap(), "\u{fffd}");
        }
    }

    #[test]
    fn local_service_inventory_has_distinct_keys() {
        let entries = list().unwrap();
        assert!(!entries.is_empty());
        let ids: std::collections::HashSet<_> = entries.iter().map(|e| &e.id).collect();
        assert_eq!(ids.len(), entries.len());
    }
}
