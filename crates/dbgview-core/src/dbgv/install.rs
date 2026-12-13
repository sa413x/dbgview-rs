//! The temporary driver service: installed when kernel capture starts, removed when it
//! stops.
//!
//! The user keeps their copy of the driver next to the executable ([`DRIVER_FILE`]).
//! Installing copies it into `System32\drivers`, where only administrators can write,
//! and checks that copy is a validly signed Sysinternals DebugView driver: the file
//! checked is the file the service loads. Right after starting, the service is marked
//! for deletion and the copy scheduled for deletion at reboot, so even when neither
//! the program nor its guard ([`super::guard`]) gets to clean up, the next boot does.
//! The service display name carries the owner's process id; a service whose owner is
//! gone is stale and may be removed by anyone.

use std::path::{Path, PathBuf};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_EXISTS,
    ERROR_SERVICE_MARKED_FOR_DELETE,
};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
    WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WinVerifyTrust,
};
use windows_sys::Win32::Storage::FileSystem::{
    CopyFileW, DELETE, DeleteFileW, GetFileVersionInfoSizeW, GetFileVersionInfoW,
    MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW, VerQueryValueW,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, CreateServiceW, DeleteService, OpenSCManagerW,
    OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatus, SC_HANDLE,
    SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SERVICE_CONTROL_STOP, SERVICE_DEMAND_START,
    SERVICE_ERROR_NORMAL, SERVICE_KERNEL_DRIVER, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_START, SERVICE_STATUS, SERVICE_STOP, SERVICE_STOPPED, StartServiceW,
};
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;

use crate::capture::CaptureError;
use crate::win::{from_wide, last_error, process_alive, wide};

pub const SERVICE: &str = "dbgv-rs";
/// The user's copy of the driver, next to the executable.
pub const DRIVER_FILE: &str = "dbgv-rs.sys";
/// Where the service loads the driver from, relative to `%SystemRoot%`.
const DRIVER_PATH: &str = r"System32\drivers\dbgv-rs.sys";
const DISPLAY_PREFIX: &str = "DebugView-rs kernel capture (pid ";

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn open_scm(access: u32) -> Result<ScHandle, u32> {
    let h = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
    if h.is_null() {
        Err(last_error())
    } else {
        Ok(ScHandle(h))
    }
}

fn open_service(scm: &ScHandle, access: u32) -> Option<ScHandle> {
    let name = wide(SERVICE);
    let h = unsafe { OpenServiceW(scm.0, name.as_ptr(), access) };
    (!h.is_null()).then_some(ScHandle(h))
}

fn system_root() -> PathBuf {
    // Not %SystemRoot%: the environment comes from the (unelevated) user, the service
    // path is resolved against the real one.
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    PathBuf::from(from_wide(&buf[..n.min(buf.len())]))
}

fn installed_path() -> PathBuf {
    system_root().join(DRIVER_PATH)
}

/// The user's driver file, if present next to the running executable.
fn source_path() -> Option<PathBuf> {
    let path = std::env::current_exe().ok()?.parent()?.join(DRIVER_FILE);
    path.is_file().then_some(path)
}

pub(super) fn driver_present() -> bool {
    source_path().is_some()
}

fn wide_path(p: &Path) -> Vec<u16> {
    wide(&p.to_string_lossy())
}

/// Deletes the installed copy, or at the next reboot when it is still loaded.
fn remove_driver_file(path: &Path) {
    let w = wide_path(path);
    unsafe {
        if DeleteFileW(w.as_ptr()) == 0 {
            MoveFileExW(w.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT);
        }
    }
}

/// Valid Authenticode signature (the driver is attestation-signed by Microsoft).
fn signed(path: &Path) -> bool {
    let w = wide_path(path);
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: w.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data: WINTRUST_DATA = unsafe { std::mem::zeroed() };
    data.cbStruct = size_of::<WINTRUST_DATA>() as u32;
    data.dwUIChoice = WTD_UI_NONE;
    data.fdwRevocationChecks = WTD_REVOKE_NONE;
    data.dwUnionChoice = WTD_CHOICE_FILE;
    data.Anonymous.pFile = &mut file;
    data.dwStateAction = WTD_STATEACTION_VERIFY;
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe {
        WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast(),
        )
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe {
        WinVerifyTrust(
            std::ptr::null_mut(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast(),
        )
    };
    status == 0
}

/// A version resource string of the file's first translation.
fn version_string(path: &Path, key: &str) -> Option<String> {
    let w = wide_path(path);
    unsafe {
        let size = GetFileVersionInfoSizeW(w.as_ptr(), std::ptr::null_mut());
        if size == 0 {
            return None;
        }
        let mut block = vec![0u8; size as usize];
        if GetFileVersionInfoW(w.as_ptr(), 0, size, block.as_mut_ptr().cast()) == 0 {
            return None;
        }
        let query = |sub: &str| -> Option<(*const u16, usize)> {
            let sub = wide(sub);
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            (VerQueryValueW(block.as_ptr().cast(), sub.as_ptr(), &mut p, &mut len) != 0
                && !p.is_null())
            .then_some((p as *const u16, len as usize))
        };
        let (t, len) = query(r"\VarFileInfo\Translation")?;
        if len < 4 {
            return None;
        }
        let (lang, codepage) = (*t, *t.add(1));
        let (s, n) = query(&format!(r"\StringFileInfo\{lang:04x}{codepage:04x}\{key}"))?;
        Some(from_wide(std::slice::from_raw_parts(s, n)))
    }
}

/// Signed, and the signed version resource names the Sysinternals DebugView driver.
fn genuine_driver(path: &Path) -> bool {
    signed(path)
        && version_string(path, "CompanyName").is_some_and(|c| c.contains("Sysinternals"))
        && version_string(path, "OriginalFilename")
            .is_some_and(|f| f.eq_ignore_ascii_case("dbgv.sys"))
}

fn owner_pid(svc: &ScHandle) -> Option<u32> {
    let mut needed = 0u32;
    unsafe { QueryServiceConfigW(svc.0, std::ptr::null_mut(), 0, &mut needed) };
    let mut buf = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    let cfg = buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW;
    if unsafe { QueryServiceConfigW(svc.0, cfg, (buf.len() * 8) as u32, &mut needed) } == 0 {
        return None;
    }
    let name = unsafe { (*cfg).lpDisplayName };
    if name.is_null() {
        return None;
    }
    let len = (0..).take_while(|&i| unsafe { *name.add(i) } != 0).count();
    let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, len) });
    name.strip_prefix(DISPLAY_PREFIX)?
        .strip_suffix(')')?
        .parse()
        .ok()
}

/// A service nobody owns any more: its owner exited (or it is not ours at all).
fn stale(svc: &ScHandle) -> bool {
    owner_pid(svc).is_none_or(|pid| !process_alive(pid))
}

/// Stops the service, marks it for deletion and waits until the driver is unloaded.
fn stop_and_delete(svc: &ScHandle) {
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    unsafe {
        // Both fail harmlessly when not running / already marked.
        ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st);
        DeleteService(svc.0);
    }
    for _ in 0..100 {
        if unsafe { QueryServiceStatus(svc.0, &mut st) } == 0
            || st.dwCurrentState == SERVICE_STOPPED
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The driver service this process installed (or took over); removed on drop. The
/// entry itself disappears when the handle closes right after.
pub struct Service(ScHandle);

impl Drop for Service {
    fn drop(&mut self) {
        stop_and_delete(&self.0);
        remove_driver_file(&installed_path());
    }
}

const ACCESS: u32 =
    SERVICE_START | SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG | DELETE;

/// Installs and starts the driver service.
pub fn install() -> Result<Service, CaptureError> {
    let src = source_path().ok_or(CaptureError::DriverMissing)?;
    let dst = installed_path();
    let (ws, wd) = (wide_path(&src), wide_path(&dst));
    if unsafe { CopyFileW(ws.as_ptr(), wd.as_ptr(), 0) } == 0 {
        return Err(match last_error() {
            ERROR_ACCESS_DENIED => CaptureError::AccessDenied,
            e => CaptureError::Os("copy dbgv-rs.sys to System32\\drivers", e),
        });
    }
    if !genuine_driver(&dst) {
        remove_driver_file(&dst);
        return Err(CaptureError::DriverUntrusted);
    }
    // If nothing below gets to remove the copy, the next boot does.
    unsafe { MoveFileExW(wd.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };

    let scm = open_scm(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE).map_err(|e| match e {
        ERROR_ACCESS_DENIED => CaptureError::AccessDenied,
        e => CaptureError::Os("OpenSCManager", e),
    })?;
    // Left behind by a crash whose guard did not run either.
    if let Some(old) = open_service(&scm, ACCESS) {
        stop_and_delete(&old);
    }
    // Cover a crash from here on.
    super::guard::ensure();

    let name = wide(SERVICE);
    let display = wide(&format!("{DISPLAY_PREFIX}{})", unsafe {
        GetCurrentProcessId()
    }));
    let path = wide(DRIVER_PATH);
    let mut tries = 0;
    let svc = loop {
        let h = unsafe {
            CreateServiceW(
                scm.0,
                name.as_ptr(),
                display.as_ptr(),
                ACCESS,
                SERVICE_KERNEL_DRIVER,
                SERVICE_DEMAND_START,
                SERVICE_ERROR_NORMAL,
                path.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if !h.is_null() {
            break Service(ScHandle(h));
        }
        match last_error() {
            // A previous entry is still going away (someone holds a handle to it).
            ERROR_SERVICE_MARKED_FOR_DELETE | ERROR_SERVICE_EXISTS if tries < 30 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            ERROR_ACCESS_DENIED => return Err(CaptureError::AccessDenied),
            e => return Err(CaptureError::Os("CreateService(dbgv-rs)", e)),
        }
    };
    if unsafe { StartServiceW(svc.0.0, 0, std::ptr::null()) } == 0 {
        let e = last_error();
        if e != ERROR_SERVICE_ALREADY_RUNNING {
            return Err(CaptureError::Os("StartService(dbgv-rs)", e)); // `svc` drop removes it
        }
    }
    // Deleted as soon as it stops, at the latest on reboot.
    unsafe { DeleteService(svc.0.0) };
    Ok(svc)
}

/// Takes over the service of a crashed owner when its driver is still loaded, so that
/// this process unloads it. `None` when the loaded driver belongs to someone else.
pub fn adopt() -> Option<Service> {
    let scm = open_scm(SC_MANAGER_CONNECT).ok()?;
    let svc = open_service(&scm, ACCESS)?;
    if !stale(&svc) {
        return None;
    }
    super::guard::ensure();
    unsafe { DeleteService(svc.0) };
    Some(Service(svc))
}

/// Guard side: removes the service once its owner is gone.
pub(super) fn cleanup_stale() {
    let Ok(scm) = open_scm(SC_MANAGER_CONNECT) else {
        return;
    };
    let Some(svc) = open_service(&scm, ACCESS) else {
        return;
    };
    if stale(&svc) {
        drop(Service(svc));
    }
}
