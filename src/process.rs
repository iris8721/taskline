mod commands;
mod icons;
mod metadata;

pub use icons::Icons;
pub(crate) use icons::startup_icon_path;
pub use metadata::Metadata;

use crate::model::ProcessId;
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{FILETIME, HANDLE, WAIT_FAILED, WAIT_TIMEOUT},
    Security::{
        GetLengthSid, GetTokenInformation, SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    },
    System::Threading::*,
};

#[derive(Clone, Copy)]
pub enum Action {
    End,
    BelowNormal,
    Normal,
    AboveNormal,
    Efficiency,
    Location,
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn created(process: HANDLE) -> io::Result<u64> {
    let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: All FILETIME outputs are distinct and writable.
    check(unsafe { GetProcessTimes(process, &mut start, &mut end, &mut kernel, &mut user) })?;
    Ok((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

pub(crate) fn open(id: ProcessId, access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: The handle is non-inheritable and owned by this call on success.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | access, 0, id.pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcess returned a fresh, non-null, closable handle.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    if id.created == 0 || created(raw)? != id.created {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "The selected process has exited",
        ));
    }
    Ok(handle)
}

pub(crate) fn query_token(process: HANDLE) -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: OpenProcessToken writes a fresh, closable token handle on success.
    unsafe {
        check(OpenProcessToken(process, TOKEN_QUERY, &mut token))?;
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

#[repr(C)]
pub(crate) struct User {
    token: TOKEN_USER,
    sid: [u8; SECURITY_MAX_SID_SIZE as usize],
}

impl User {
    pub(crate) fn new() -> Self {
        Self {
            token: TOKEN_USER::default(),
            sid: [0; SECURITY_MAX_SID_SIZE as usize],
        }
    }

    fn read(&mut self, process: HANDLE) -> io::Result<&[u8]> {
        self.read_token(&query_token(process)?)
    }

    pub(crate) fn read_token(&mut self, token: &OwnedHandle) -> io::Result<&[u8]> {
        let mut bytes = 0;
        // SAFETY: TokenUser writes a TOKEN_USER and its SID into this aligned buffer.
        // Borrowing self keeps the embedded SID pointer valid for the returned slice.
        unsafe {
            check(GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                (self as *mut Self).cast(),
                size_of::<Self>() as u32,
                &mut bytes,
            ))?;
            let sid = self.token.User.Sid;
            Ok(std::slice::from_raw_parts(
                sid.cast(),
                GetLengthSid(sid) as usize,
            ))
        }
    }
}

fn image(process: HANDLE, buffer: &mut Vec<u16>) -> io::Result<&[u16]> {
    buffer.resize(32768, 0);
    let mut len = buffer.len() as u32;
    // SAFETY: len includes room for the terminating NUL, excluded on return.
    check(unsafe {
        QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len)
    })?;
    Ok(&buffer[..=len as usize])
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Choose an unprotected, noncritical process owned by your account, other than Taskline",
    )
}

fn checked_process(id: ProcessId, access: u32) -> io::Result<OwnedHandle> {
    if id.pid <= 4 || id.pid == std::process::id() {
        return Err(denied());
    }
    let handle = open(id, access | PROCESS_SYNCHRONIZE)?;
    let raw = handle.as_raw_handle();
    let mut critical = 0;
    let mut level = PROCESS_PROTECTION_LEVEL_INFORMATION::default();
    // SAFETY: The handle has query and synchronize rights; both outputs match their API types.
    unsafe {
        match WaitForSingleObject(raw, 0) {
            WAIT_TIMEOUT => {}
            WAIT_FAILED => return Err(io::Error::last_os_error()),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "The selected process has exited",
                ));
            }
        }
        check(IsProcessCritical(raw, &mut critical))?;
        check(GetProcessInformation(
            raw,
            ProcessProtectionLevelInfo,
            (&raw mut level).cast(),
            size_of_val(&level) as u32,
        ))?;
        if critical != 0
            || level.ProtectionLevel != PROTECTION_LEVEL_NONE
            || User::new().read(raw)? != User::new().read(GetCurrentProcess())?
        {
            return Err(denied());
        }
    }
    Ok(handle)
}

fn toggle_eco(power: &mut PROCESS_POWER_THROTTLING_STATE) {
    let speed = PROCESS_POWER_THROTTLING_EXECUTION_SPEED;
    if power.ControlMask & power.StateMask & speed != 0 {
        power.ControlMask &= !speed;
        power.StateMask &= !speed;
    } else {
        power.ControlMask |= speed;
        power.StateMask |= speed;
    }
}

pub fn apply(id: ProcessId, action: Action) -> io::Result<()> {
    let access = match action {
        Action::End => PROCESS_TERMINATE,
        Action::Location => 0,
        _ => PROCESS_SET_INFORMATION,
    };
    let handle = checked_process(id, access)?;
    let raw = handle.as_raw_handle();
    // SAFETY: Use the exact handle checked above, never a second PID lookup. The power
    // query and update use the same versioned structure and preserve unrelated policy.
    unsafe {
        match action {
            Action::End => check(TerminateProcess(raw, 1)),
            Action::BelowNormal => check(SetPriorityClass(raw, BELOW_NORMAL_PRIORITY_CLASS)),
            Action::Normal => check(SetPriorityClass(raw, NORMAL_PRIORITY_CLASS)),
            Action::AboveNormal => check(SetPriorityClass(raw, ABOVE_NORMAL_PRIORITY_CLASS)),
            Action::Efficiency => {
                let mut power = PROCESS_POWER_THROTTLING_STATE {
                    Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                    ..Default::default()
                };
                let bytes = size_of_val(&power) as u32;
                check(GetProcessInformation(
                    raw,
                    ProcessPowerThrottling,
                    (&raw mut power).cast(),
                    bytes,
                ))?;
                toggle_eco(&mut power);
                check(SetProcessInformation(
                    raw,
                    ProcessPowerThrottling,
                    (&raw const power).cast(),
                    bytes,
                ))
            }
            Action::Location => icons::reveal(image(raw, &mut Vec::new())?),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_self_and_recycled_pid() {
        let id = ProcessId {
            pid: std::process::id(),
            // SAFETY: GetCurrentProcess returns a borrowed pseudo-handle valid for this process.
            created: created(unsafe { GetCurrentProcess() }).unwrap(),
        };
        assert_eq!(
            checked_process(id, 0).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            open(
                ProcessId {
                    created: id.created + 1,
                    ..id
                },
                0
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn efficiency_preserves_explicit_timer_policy_and_releases_speed() {
        let timer = PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
        let mut power = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: timer,
            StateMask: 0,
        };
        toggle_eco(&mut power);
        assert_eq!(power.StateMask, PROCESS_POWER_THROTTLING_EXECUTION_SPEED);
        assert_eq!(power.ControlMask, timer | power.StateMask);
        toggle_eco(&mut power);
        assert_eq!((power.ControlMask, power.StateMask), (timer, 0));
    }
}
