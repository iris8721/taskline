use crate::{
    highlight::Kind,
    process::{User, query_token},
};
use std::{ffi::c_void, os::windows::io::AsRawHandle, ptr::null_mut, sync::Arc};
use windows_sys::Win32::{
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE},
    Security::{
        GetTokenInformation, IsWellKnownSid, TokenElevation, TokenUIAccess, WinLocalSystemSid,
    },
    Storage::Packaging::Appx::{
        APPLICATION_USER_MODEL_ID_MAX_LENGTH, GetApplicationUserModelId, GetPackageFullName,
    },
    System::{
        Diagnostics::Debug::CheckRemoteDebuggerPresent, JobObjects::IsProcessInJob, Threading::*,
    },
};

pub(super) fn current_user() -> Option<Vec<u8>> {
    // SAFETY: GetCurrentProcess returns a borrowed pseudo-handle.
    let own = query_token(unsafe { GetCurrentProcess() }).ok()?;
    Some(User::new().read_token(&own).ok()?.to_vec())
}

fn token_classes(process: HANDLE, own: Option<&[u8]>) -> u32 {
    let Ok(token) = query_token(process) else {
        return 0;
    };
    let mut classes = 0;
    if let Ok(sid) = User::new().read_token(&token) {
        if Some(sid) == own {
            classes |= Kind::Own.bit();
        }
        // SAFETY: TokenUser supplied a complete SID. IsWellKnownSid only reads it.
        if unsafe { IsWellKnownSid(sid.as_ptr().cast_mut().cast(), WinLocalSystemSid) } != 0 {
            classes |= Kind::System.bit();
        }
    }
    for (class, kind) in [
        (TokenElevation, Kind::Elevated),
        (TokenUIAccess, Kind::UiAccess),
    ] {
        let mut value = 0u32;
        // SAFETY: TOKEN_ELEVATION contains just one DWORD, as does TokenUIAccess.
        let ok = unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                class,
                (&raw mut value).cast(),
                size_of::<u32>() as u32,
                &mut 0,
            )
        };
        if ok != 0 && value != 0 {
            classes |= kind.bit();
        }
    }
    classes
}

fn application_id(process: HANDLE) -> Option<Arc<str>> {
    let mut text = [0u16; APPLICATION_USER_MODEL_ID_MAX_LENGTH as usize + 1];
    let mut len = text.len() as u32;
    // SAFETY: The supplied length counts WCHARs, including space for the final NUL.
    if unsafe { GetApplicationUserModelId(process, &mut len, text.as_mut_ptr()) } != ERROR_SUCCESS {
        return None;
    }
    let text = text.get(..len as usize)?.strip_suffix(&[0])?;
    if text.is_empty() {
        return None;
    }
    Some(String::from_utf16(text).ok()?.into())
}

pub(super) struct Identity {
    pub classes: u32,
    pub app_id: Option<Arc<str>>,
}

impl Identity {
    pub(super) fn query(process: HANDLE, own: Option<&[u8]>) -> Self {
        let mut classes = token_classes(process, own);
        // SAFETY: A zero-sized query only returns the required package name length.
        let result = unsafe { GetPackageFullName(process, &mut 0, null_mut()) };
        let app_id = if result == ERROR_INSUFFICIENT_BUFFER {
            classes |= Kind::Packaged.bit();
            application_id(process)
        } else {
            None
        };
        Self { classes, app_id }
    }
}

#[cfg_attr(
    target_arch = "x86",
    link(name = "ntdll", kind = "raw-dylib", import_name_type = "undecorated")
)]
#[cfg_attr(not(target_arch = "x86"), link(name = "ntdll", kind = "raw-dylib"))]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: HANDLE,
        class: i32,
        output: *mut c_void,
        bytes: u32,
        returned: *mut u32,
    ) -> i32;
}

#[repr(C)]
struct ExtendedBasicInformation {
    size: usize,
    basic: PROCESS_BASIC_INFORMATION,
    flags: u32,
}

fn extended(process: HANDLE) -> u32 {
    const BASIC_INFORMATION: i32 = 0;
    let mut info = ExtendedBasicInformation {
        size: size_of::<ExtendedBasicInformation>(),
        basic: PROCESS_BASIC_INFORMATION::default(),
        flags: 0,
    };
    // SAFETY: The extended ProcessBasicInformation buffer is sized and initialized;
    // only its flags are used, never addresses returned in the basic information.
    let status = unsafe {
        NtQueryInformationProcess(
            process,
            BASIC_INFORMATION,
            (&raw mut info).cast(),
            info.size as u32,
            null_mut(),
        )
    };
    if status < 0 {
        return 0;
    }
    let mut classes = 0;
    for (flag, kind) in [
        (1, Kind::Protected),
        (1 << 1, Kind::Wow64),
        (1 << 5, Kind::Background),
        (1 << 8, Kind::Subsystem),
    ] {
        if info.flags & flag != 0 {
            classes |= kind.bit();
        }
    }
    classes
}

pub(super) fn live(process: HANDLE) -> u32 {
    let mut classes = extended(process);
    let mut debugged = 0;
    let mut in_job = 0;
    let mut power = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ..Default::default()
    };
    // SAFETY: The same query handle remains open throughout. Both BOOL outputs and
    // the versioned power policy buffer are writable; null selects any job.
    unsafe {
        if CheckRemoteDebuggerPresent(process, &mut debugged) != 0 && debugged != 0 {
            classes |= Kind::Debugged.bit();
        }
        if IsProcessInJob(process, null_mut(), &mut in_job) != 0 && in_job != 0 {
            classes |= Kind::Job.bit();
        }
        if GetProcessInformation(
            process,
            ProcessPowerThrottling,
            (&raw mut power).cast(),
            size_of_val(&power) as u32,
        ) != 0
            && power.ControlMask & power.StateMask & PROCESS_POWER_THROTTLING_EXECUTION_SPEED != 0
        {
            classes |= Kind::Efficiency.bit();
        }
    }
    classes
}
