//! Thin Win32 helpers shared by all crates.

use std::ffi::c_void;
use std::sync::LazyLock;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LUID,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY,
    TokenElevation,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

/// NUL-terminated UTF-16 copy of `s`.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// String from a UTF-16 buffer, stopping at the first NUL.
pub fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Owned kernel handle, closed on drop.
pub struct Handle(HANDLE);

// Kernel handles are process-wide and usable from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    pub fn new(h: HANDLE) -> Option<Self> {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Handle(h))
        }
    }
    #[inline]
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

#[inline]
pub fn last_error() -> u32 {
    unsafe { GetLastError() }
}

/// System message text for a Win32 error code.
pub fn error_text(code: u32) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe {
        FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            std::ptr::null(),
            code,
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null(),
        )
    };
    let s = String::from_utf16_lossy(&buf[..n as usize]);
    let s = s.trim_end();
    if s.is_empty() {
        format!("error {code}")
    } else {
        format!("{s} ({code})")
    }
}

fn process_token(access: u32) -> Option<Handle> {
    let mut token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) } == 0 {
        return None;
    }
    Handle::new(token)
}

static ELEVATED: LazyLock<bool> = LazyLock::new(|| {
    let Some(token) = process_token(TOKEN_QUERY) else {
        return false;
    };
    let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenElevation,
            (&mut e as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    ok != 0 && e.TokenIsElevated != 0
});

/// True while a process with this id runs (also when it is not ours to open).
pub fn process_alive(pid: u32) -> bool {
    match Handle::new(unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) }) {
        Some(h) => (unsafe { WaitForSingleObject(h.raw(), 0) }) == WAIT_TIMEOUT,
        None => last_error() == ERROR_ACCESS_DENIED,
    }
}

/// True when the process token is elevated (UAC "Run as administrator").
pub fn is_elevated() -> bool {
    *ELEVATED
}

/// Enables a privilege (e.g. `SeDebugPrivilege`) in the process token.
pub fn enable_privilege(name: &str) -> bool {
    let Some(token) = process_token(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY) else {
        return false;
    };
    let mut luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    let wname = wide(name);
    if unsafe { LookupPrivilegeValueW(std::ptr::null(), wname.as_ptr(), &mut luid) } == 0 {
        return false;
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    let ok = unsafe {
        AdjustTokenPrivileges(
            token.raw(),
            0,
            &tp,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    // AdjustTokenPrivileges succeeds with ERROR_NOT_ALL_ASSIGNED when the privilege is absent.
    ok != 0 && last_error() == 0
}

/// Address of an ntdll export (undocumented native APIs).
pub fn ntdll_proc(name: &'static [u8]) -> Option<*const c_void> {
    debug_assert!(name.ends_with(b"\0"));
    let ntdll = wide("ntdll.dll");
    unsafe {
        let module = GetModuleHandleW(ntdll.as_ptr());
        if module.is_null() {
            return None;
        }
        GetProcAddress(module, name.as_ptr()).map(|f| f as *const c_void)
    }
}
