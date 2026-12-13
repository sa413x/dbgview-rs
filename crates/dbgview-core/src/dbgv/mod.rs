//! Kernel `DbgPrint` capture through the Sysinternals DebugView driver (`dbgv.sys`).
//!
//! The driver is not shipped with dbgview-rs: the user copies it out of their own
//! DebugView ([`extract_driver`]) and keeps it next to the executable as
//! [`DRIVER_FILE`]. Capture installs it as a temporary service while it runs
//! ([`install`]) and a guard process removes it after a crash ([`guard`]).
//!
//! Protocol of driver interface version 800 (DebugView 5.x), device `\\.\Dbgv`:
//! - Opening requires an enabled `SeDebugPrivilege`; a second concurrent open fails with
//!   `ERROR_INVALID_FUNCTION`. Opening allocates ~4 MB of 4 KiB buffers; closing unhooks
//!   the print callback and frees them.
//! - IOCTLs, device type 0x8305: `0x00` hook (`DbgSetDebugPrintCallback`), `0x04` unhook,
//!   `0x08` discard buffered output, `0x0F` (METHOD_NEITHER) read the oldest buffer into
//!   an output of at least 0xFF0 bytes (0 bytes: nothing buffered), `0x24` interface
//!   version, `0x34`/`0x38` emit unterminated fragments as records immediately / hold
//!   them until the next `\n`.
//! - A read returns records `seq:u32, system_time:u64 (FILETIME), qpc:u64, text`; the
//!   text is NUL-terminated and padded so the record takes `20 + (strlen + 4) & !3`
//!   bytes. The driver splits output at `\n` (dropping it), turns tabs into spaces and
//!   truncates lines at 1023 bytes. Records carry no process id.
//! - The driver reads the service's `Start` value at load: anything but 3 (demand) turns
//!   on boot-time buffering, after which it resets the value to 3.

mod guard;
mod install;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_INVALID_FUNCTION, ERROR_PATH_NOT_FOUND,
    FreeLibrary, GENERIC_READ, GENERIC_WRITE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::LibraryLoader::{
    FindResourceW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE, LoadLibraryExW,
    LoadResource, LockResource, SizeofResource,
};
use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_sys::Win32::System::SystemInformation::{
    IMAGE_FILE_MACHINE, IMAGE_FILE_MACHINE_AMD64, IMAGE_FILE_MACHINE_ARM64,
    IMAGE_FILE_MACHINE_I386, IMAGE_FILE_MACHINE_UNKNOWN,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, IsWow64Process2, SetEvent, WaitForSingleObject,
};

use crate::capture::{BatchTx, CaptureError, Input, MAX_BATCH, NO_PID, RawBatch, Source, send};
use crate::ingest::IngestShared;
use crate::time::{self, TICKS_PER_SEC};
use crate::win::{Handle, enable_privilege, error_text, last_error, wide};

pub use install::{DRIVER_FILE, SERVICE};

pub const DOWNLOAD_URL: &str = "https://learn.microsoft.com/sysinternals/downloads/debugview";
/// Copies the driver next to the executables (the user substitutes their path).
pub const EXTRACT_COMMAND: &str = r"dbgcat --extract-driver C:\path\to\dbgview64.exe";

/// Setup steps as plain text (`dbgcat --help`).
pub fn setup_help() -> String {
    format!(
        "\
Kernel capture uses the Sysinternals DebugView driver (dbgv.sys) when {DRIVER_FILE}
lies next to the program, and ETW otherwise. Lines captured through the driver have
no process id. The driver is not shipped with dbgview-rs; copy it out of your own
DebugView once:

  1. Download DebugView: {DOWNLOAD_URL}
  2. {EXTRACT_COMMAND}

While kernel capture runs, the driver is installed as the temporary service {SERVICE};
it is removed when capture stops or the program exits, and after a crash too. Only one
program can use the driver at a time, so Sysinternals DebugView cannot capture kernel
output while dbgview-rs does."
    )
}

/// Runs the driver guard when this process was started as one; call first thing in
/// `main` and exit with the returned code.
pub fn guard_entry() -> Option<i32> {
    guard::run()
}

const DEVICE: &str = r"\\.\Dbgv";
const INTERFACE_VERSION: u32 = 800;
const IOCTL_HOOK: u32 = 0x8305_0000;
const IOCTL_UNHOOK: u32 = 0x8305_0004;
const IOCTL_CLEAR: u32 = 0x8305_0008;
const IOCTL_READ: u32 = 0x8305_000F;
const IOCTL_VERSION: u32 = 0x8305_0024;
const IOCTL_EMIT_FRAGMENTS: u32 = 0x8305_0034;
const IOCTL_JOIN_FRAGMENTS: u32 = 0x8305_0038;
/// One driver buffer; reads need at least 0xFF0 bytes of output.
const READ_SIZE: usize = 0x1000;
const HEADER: usize = 20;
/// Poll interval when the driver has nothing buffered (it cannot signal new output).
const POLL_MS: u32 = 10;

fn ioctl(dev: &Handle, code: u32, out: &mut [u8]) -> Result<usize, u32> {
    let mut n = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            dev.raw(),
            code,
            std::ptr::null(),
            0,
            out.as_mut_ptr().cast(),
            out.len() as u32,
            &mut n,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(n as usize)
    }
}

fn command(dev: &Handle, code: u32, what: &'static str) -> Result<(), CaptureError> {
    ioctl(dev, code, &mut [])
        .map(drop)
        .map_err(|e| CaptureError::Os(what, e))
}

fn fragment_mode(merge: bool) -> u32 {
    // Merging is otherwise done per process by the ingest thread; driver records have no
    // process, so the driver's own (global) joining is the only option.
    if merge {
        IOCTL_JOIN_FRAGMENTS
    } else {
        IOCTL_EMIT_FRAGMENTS
    }
}

fn open_device() -> Result<Handle, u32> {
    let name = wide(DEVICE);
    let h = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    Handle::new(h).ok_or_else(last_error)
}

fn device_error(e: u32) -> CaptureError {
    match e {
        ERROR_ACCESS_DENIED => CaptureError::AccessDenied,
        ERROR_INVALID_FUNCTION => CaptureError::DriverBusy,
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => CaptureError::DriverMissing,
        e => CaptureError::Os("CreateFile(\\\\.\\Dbgv)", e),
    }
}

/// Opens the driver, installing its service when it is not loaded. The service is
/// ours to remove when we installed it or took it over from a crashed owner.
fn connect() -> Result<(Option<install::Service>, Handle), CaptureError> {
    if under_wow64() {
        return Err(if install::driver_present() {
            CaptureError::DriverWow64
        } else {
            CaptureError::DriverMissing
        });
    }
    // The driver refuses clients without an enabled SeDebugPrivilege.
    if !enable_privilege("SeDebugPrivilege") {
        return Err(CaptureError::AccessDenied);
    }
    match open_device() {
        Ok(dev) => Ok((install::adopt(), dev)),
        Err(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => {
            let service = install::install()?;
            // On failure `service` drops and is removed again.
            let dev = open_device().map_err(device_error)?;
            Ok((Some(service), dev))
        }
        Err(e) => Err(device_error(e)),
    }
}

/// A running driver client. Dropping it unhooks the driver, closes the device and
/// removes the driver service when this process installed it.
pub struct DriverCapture {
    stop: Arc<Handle>,
    thread: Option<JoinHandle<()>>,
    // Dropped after the thread has closed the device (see Drop).
    _service: Option<install::Service>,
}

impl DriverCapture {
    /// `shared.merge_partial` is followed while capturing (see [`fragment_mode`]).
    pub fn start(tx: BatchTx, shared: Arc<IngestShared>) -> Result<Self, CaptureError> {
        // Bound in this order so that an early return closes the device first.
        let (service, dev) = connect()?;
        let mut v = [0u8; 4];
        let version = match ioctl(&dev, IOCTL_VERSION, &mut v) {
            Ok(4) => u32::from_le_bytes(v),
            Ok(_) => 0,
            Err(e) => return Err(CaptureError::Os("driver version query", e)),
        };
        if version != INTERFACE_VERSION {
            return Err(CaptureError::DriverVersion(version));
        }
        // Discard output left from an earlier client (after boot-time buffering this
        // keeps the boot log and ends buffering).
        command(&dev, IOCTL_CLEAR, "driver reset")?;
        let merge = shared.merge_partial.load(Ordering::Relaxed);
        command(&dev, fragment_mode(merge), "driver setup")?;
        command(&dev, IOCTL_HOOK, "DbgPrint hook")?;

        let stop = Handle::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
            .map(Arc::new)
            .ok_or_else(|| CaptureError::Os("CreateEvent", last_error()))?;
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("dbgv-driver".into())
            .spawn(move || reader(dev, &thread_stop, shared, merge, tx))
            .map_err(|_| CaptureError::Os("spawn", 0))?;
        Ok(DriverCapture {
            stop,
            thread: Some(thread),
            _service: service,
        })
    }
}

impl Drop for DriverCapture {
    fn drop(&mut self) {
        unsafe { SetEvent(self.stop.raw()) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// QPC → FILETIME, anchored to a fresh (QPC, system time) pair at each read.
struct Clock {
    freq: i128,
}

impl Clock {
    fn new() -> Self {
        let mut f = 0i64;
        unsafe { QueryPerformanceFrequency(&mut f) };
        Clock {
            freq: f.max(1) as i128,
        }
    }

    fn anchor(&self) -> (u64, i64) {
        let mut qpc = 0i64;
        unsafe { QueryPerformanceCounter(&mut qpc) };
        (time::now(), qpc)
    }

    /// Precise time of a record. The driver's coarse system time (one clock tick
    /// resolution) wins when QPC is not comparable, e.g. across sleep.
    fn convert(&self, (now, now_qpc): (u64, i64), qpc: u64, system_time: u64) -> u64 {
        let delta = qpc as i64 as i128 - now_qpc as i128;
        let t = now as i128 + delta * TICKS_PER_SEC as i128 / self.freq;
        if (t - system_time as i128).abs() > 2 * TICKS_PER_SEC as i128 {
            system_time
        } else {
            t as u64
        }
    }
}

/// Calls `f(system_time, qpc, text)` for each record of a driver read.
fn parse_records(buf: &[u8], mut f: impl FnMut(u64, u64, &[u8])) {
    let mut off = 0;
    while off + HEADER <= buf.len() {
        let rec = &buf[off..];
        let system_time = u64::from_le_bytes(rec[4..12].try_into().expect("8 bytes"));
        let qpc = u64::from_le_bytes(rec[12..20].try_into().expect("8 bytes"));
        let body = &rec[HEADER..];
        let len = body.iter().position(|&b| b == 0).unwrap_or(body.len());
        f(system_time, qpc, &body[..len]);
        off += HEADER + ((len + 4) & !3);
    }
}

/// Reads everything the driver has buffered into `batch`. False when the ingest
/// thread is gone.
fn drain(dev: &Handle, buf: &mut [u8], clock: &Clock, batch: &mut RawBatch, tx: &BatchTx) -> bool {
    while let Ok(n) = ioctl(dev, IOCTL_READ, buf) {
        if n == 0 {
            break;
        }
        let now = clock.anchor();
        parse_records(&buf[..n.min(buf.len())], |system_time, qpc, text| {
            batch.push(clock.convert(now, qpc, system_time), NO_PID, text);
        });
        if batch.items.len() >= MAX_BATCH && !send(tx, batch, Source::Kernel) {
            return false;
        }
    }
    batch.is_empty() || send(tx, batch, Source::Kernel)
}

fn reader(dev: Handle, stop: &Handle, shared: Arc<IngestShared>, mut merge: bool, tx: BatchTx) {
    let mut buf = vec![0u8; READ_SIZE];
    let mut batch = RawBatch::new(Source::Kernel);
    let clock = Clock::new();
    loop {
        let want = shared.merge_partial.load(Ordering::Relaxed);
        if want != merge && ioctl(&dev, fragment_mode(want), &mut []).is_ok() {
            merge = want;
        }
        if !drain(&dev, &mut buf, &clock, &mut batch, &tx) {
            break;
        }
        if unsafe { WaitForSingleObject(stop.raw(), POLL_MS) } != WAIT_TIMEOUT {
            break;
        }
    }
    let _ = ioctl(&dev, IOCTL_UNHOOK, &mut []);
    drain(&dev, &mut buf, &clock, &mut batch, &tx);
    if !batch.is_empty() {
        let _ = tx.send(Input::Batch(batch));
    }
}

/// A 32-bit build on 64-bit Windows. File system redirection would copy the driver into
/// `SysWOW64\drivers`, where the service never looks, and the guard would clean up there.
fn under_wow64() -> bool {
    let (mut process, mut native) = (0, 0);
    let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) };
    ok != 0 && process != IMAGE_FILE_MACHINE_UNKNOWN
}

fn native_machine() -> IMAGE_FILE_MACHINE {
    let (mut process, mut native) = (0, 0);
    if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, &mut native) } != 0 {
        return native;
    }
    if cfg!(target_arch = "aarch64") {
        IMAGE_FILE_MACHINE_ARM64
    } else if cfg!(target_arch = "x86") {
        IMAGE_FILE_MACHINE_I386
    } else {
        IMAGE_FILE_MACHINE_AMD64
    }
}

/// Machine type of a PE image.
fn pe_machine(image: &[u8]) -> Option<u16> {
    let pe = u32::from_le_bytes(image.get(0x3C..0x40)?.try_into().ok()?) as usize;
    if image.get(..2)? != b"MZ" || image.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    Some(u16::from_le_bytes(
        image.get(pe + 4..pe + 6)?.try_into().ok()?,
    ))
}

/// Copies the driver for this machine out of a Sysinternals DebugView executable
/// (`Dbgview.exe`, `dbgview64.exe`, `Dbgview64a.exe`), where it is stored as a resource.
pub fn extract_driver(exe: &Path) -> Result<Vec<u8>, String> {
    let path = wide(&exe.to_string_lossy());
    let module = unsafe {
        LoadLibraryExW(
            path.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        )
    };
    if module.is_null() {
        return Err(format!("{}: {}", exe.display(), error_text(last_error())));
    }
    let machine = native_machine();
    let kind = wide("BINRES");
    let mut found = None;
    // The 32-bit Dbgview.exe carries both drivers; the 64-bit builds only their own.
    for name in ["RCDBGSYS64", "RCDBGSYS"] {
        let name = wide(name);
        unsafe {
            let res = FindResourceW(module, name.as_ptr(), kind.as_ptr());
            if res.is_null() {
                continue;
            }
            let data = LockResource(LoadResource(module, res)) as *const u8;
            let size = SizeofResource(module, res) as usize;
            if data.is_null() || size == 0 {
                continue;
            }
            let image = std::slice::from_raw_parts(data, size);
            if pe_machine(image) == Some(machine) {
                found = Some(image.to_vec());
                break;
            }
        }
    }
    unsafe { FreeLibrary(module) };
    found.ok_or_else(|| {
        format!(
            "{}: no DebugView driver for this machine inside (expected Sysinternals DebugView)",
            exe.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(out: &mut Vec<u8>, system_time: u64, qpc: u64, text: &[u8], padding: &[u8]) {
        out.extend_from_slice(&7u32.to_le_bytes());
        out.extend_from_slice(&system_time.to_le_bytes());
        out.extend_from_slice(&qpc.to_le_bytes());
        let padded = (text.len() + 4) & !3;
        out.extend_from_slice(text);
        out.push(0);
        // The driver copies its line buffer: bytes after the NUL are stale, not zero.
        let fill = if padding.is_empty() {
            &[0u8][..]
        } else {
            padding
        };
        out.extend(fill.iter().copied().cycle().take(padded - text.len() - 1));
    }

    #[test]
    fn parses_padded_records_with_stale_bytes() {
        let mut buf = Vec::new();
        record(&mut buf, 1, 10, b"abc", b"");
        record(&mut buf, 2, 20, b"four", b"XYZW");
        record(&mut buf, 3, 30, b"", b"");
        record(&mut buf, 4, 40, b"0123456", b"Q");
        let mut got = Vec::new();
        parse_records(&buf, |st, qpc, text| {
            got.push((st, qpc, String::from_utf8(text.to_vec()).unwrap()))
        });
        let want = [
            (1, 10, "abc"),
            (2, 20, "four"),
            (3, 30, ""),
            (4, 40, "0123456"),
        ];
        let want: Vec<_> = want.iter().map(|&(a, b, c)| (a, b, c.to_owned())).collect();
        assert_eq!(got, want);
    }

    #[test]
    fn truncated_tail_is_not_read_past_the_buffer() {
        let mut buf = Vec::new();
        record(&mut buf, 1, 10, b"whole", b"");
        buf.extend_from_slice(&[0u8; HEADER - 1]);
        let mut n = 0;
        parse_records(&buf, |_, _, _| n += 1);
        assert_eq!(n, 1);
        // A text running to the end without NUL is still delivered.
        let mut buf = vec![0u8; HEADER];
        buf.extend_from_slice(b"no nul");
        let mut texts = Vec::new();
        parse_records(&buf, |_, _, t| texts.push(t.to_vec()));
        assert_eq!(texts, [b"no nul".to_vec()]);
    }

    #[test]
    fn qpc_converts_relative_to_anchor_and_falls_back_to_system_time() {
        let clock = Clock { freq: 10_000_000 };
        // 2026-12-13 as FILETIME; QPC at 0.5 s.
        let anchor = (134_103_168_000_000_000u64, 5_000_000i64);
        // 0.25 s before the anchor.
        let t = clock.convert(anchor, 2_500_000, anchor.0 - 2_500_000);
        assert_eq!(t, anchor.0 - 2_500_000);
        // QPC far off the driver's system time (e.g. across sleep): trust system time.
        let t = clock.convert(anchor, 4_000_000, anchor.0 - 600 * TICKS_PER_SEC);
        assert_eq!(t, anchor.0 - 600 * TICKS_PER_SEC);
    }
}
