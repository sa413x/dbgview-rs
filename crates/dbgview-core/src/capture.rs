//! Win32 `OutputDebugString` capture via the DBWIN protocol.
//!
//! Sender side (kernelbase): take `DBWIN_MUTEX`, wait up to 10 s for
//! `DBWIN_BUFFER_READY`, write `pid:u32` + ANSI text into the 4 KiB `DBWIN_BUFFER`
//! section, signal `DBWIN_DATA_READY`. Every process on the machine is serialized
//! behind the reader, so the reader's hot loop does nothing but copy the bytes and hand
//! the buffer back. Decoding, line assembly and everything else run on other threads.

use std::fmt;
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetEvent, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    WaitForMultipleObjects,
};

use crate::procs::ProcResolver;
use crate::time;
use crate::win::{Handle, error_text, last_error, wide};

/// Where a line came from.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Source {
    /// `OutputDebugString` in this logon session.
    Local = 0,
    /// `OutputDebugString` in session 0 (services).
    Global = 1,
    /// Kernel `DbgPrint` (DebugView driver or ETW).
    Kernel = 2,
    /// Loaded from a log file.
    File = 3,
}

impl Source {
    pub fn tag(self) -> &'static str {
        match self {
            Source::Local => "local",
            Source::Global => "global",
            Source::Kernel => "kernel",
            Source::File => "file",
        }
    }

    pub fn from_tag(s: &str) -> Option<Self> {
        Some(match s {
            "local" => Source::Local,
            "global" => Source::Global,
            "kernel" => Source::Kernel,
            "file" => Source::File,
            _ => return None,
        })
    }

    /// DBWIN messages longer than the buffer are split by the sender.
    #[inline]
    pub fn is_dbwin(self) -> bool {
        matches!(self, Source::Local | Source::Global)
    }
}

/// Process id of messages whose sender is unknown (kernel output through the DebugView
/// driver). Such lines show an empty pid and process.
pub const NO_PID: u32 = u32::MAX;

/// Displays a process id; [`NO_PID`] as nothing (padding still applies).
#[derive(Clone, Copy)]
pub struct Pid(pub u32);

impl fmt::Display for Pid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == NO_PID {
            f.pad("")
        } else {
            fmt::Display::fmt(&self.0, f)
        }
    }
}

/// One raw message: its text is the next `len` bytes of [`RawBatch::bytes`].
#[derive(Clone, Copy, Debug)]
pub struct RawItem {
    pub time: u64,
    pub pid: u32,
    pub len: u32,
}

/// Process name learned before item `at` was captured.
#[derive(Debug)]
pub struct NewName {
    pub at: u32,
    pub pid: u32,
    pub name: Box<str>,
}

/// Messages captured back-to-back by one source.
#[derive(Debug)]
pub struct RawBatch {
    pub src: Source,
    pub bytes: Vec<u8>,
    pub items: Vec<RawItem>,
    pub names: Vec<NewName>,
}

impl RawBatch {
    pub fn new(src: Source) -> Self {
        RawBatch {
            src,
            bytes: Vec::new(),
            items: Vec::new(),
            names: Vec::new(),
        }
    }

    #[inline]
    pub fn push(&mut self, time: u64, pid: u32, text: &[u8]) {
        self.bytes.extend_from_slice(text);
        self.items.push(RawItem {
            time,
            pid,
            len: text.len() as u32,
        });
    }

    #[inline]
    pub fn name(&mut self, pid: u32, name: Box<str>) {
        self.names.push(NewName {
            at: self.items.len() as u32,
            pid,
            name,
        });
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

pub enum Input {
    Batch(RawBatch),
    Stop,
}

pub type BatchTx = Sender<Input>;

/// Batches are flushed after this many messages even under sustained load.
pub(crate) const MAX_BATCH: usize = 4096;
pub(crate) const SWEEP_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    /// Another DBWIN reader (DebugView, another instance) owns the buffer.
    AlreadyRunning,
    /// Global capture, kernel capture and verbose output need an elevated process.
    AccessDenied,
    /// No DebugView driver file next to the program.
    DriverMissing,
    /// The driver file next to the program is not a signed Sysinternals DebugView driver.
    DriverUntrusted,
    /// Another program (Sysinternals DebugView) has the DebugView driver open.
    DriverBusy,
    /// A 32-bit build on 64-bit Windows cannot install the driver.
    DriverWow64,
    /// The installed DebugView driver speaks another interface version.
    DriverVersion(u32),
    Os(&'static str, u32),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureError::AlreadyRunning => f.write_str(
                "another debug output reader (DebugView or another instance) is already running",
            ),
            CaptureError::AccessDenied => {
                f.write_str("access denied: administrator rights required")
            }
            CaptureError::DriverMissing => write!(
                f,
                "the DebugView driver ({}) is not next to the program",
                crate::dbgv::DRIVER_FILE
            ),
            CaptureError::DriverUntrusted => write!(
                f,
                "{} is not a validly signed Sysinternals DebugView driver",
                crate::dbgv::DRIVER_FILE
            ),
            CaptureError::DriverBusy => f.write_str(
                "the DebugView driver is in use by another program (Sysinternals DebugView?)",
            ),
            CaptureError::DriverWow64 => {
                f.write_str("the DebugView driver needs the 64-bit build on 64-bit Windows")
            }
            CaptureError::DriverVersion(v) => write!(
                f,
                "unsupported DebugView driver (interface version {v}, expected 800)"
            ),
            CaptureError::Os(what, code) => write!(f, "{what} failed: {}", error_text(*code)),
        }
    }
}

impl std::error::Error for CaptureError {}

fn os_error(what: &'static str) -> CaptureError {
    match last_error() {
        ERROR_ACCESS_DENIED => CaptureError::AccessDenied,
        code => CaptureError::Os(what, code),
    }
}

/// Security descriptor for the DBWIN objects: everyone, all AppContainer packages and
/// low integrity senders may write. Without the explicit low label an elevated reader's
/// objects would get a high label and non-elevated senders could not signal them.
struct SecurityDescriptor(*mut core::ffi::c_void);

impl SecurityDescriptor {
    const SDDL: &str =
        "D:(A;;GA;;;WD)(A;;GA;;;AC)(A;;GA;;;S-1-15-2-2)(A;;GA;;;SY)(A;;GA;;;BA)S:(ML;;NW;;;LW)";

    fn new() -> Self {
        let sddl = wide(Self::SDDL);
        let mut psd = std::ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut psd,
                std::ptr::null_mut(),
            )
        };
        SecurityDescriptor(if ok != 0 { psd } else { std::ptr::null_mut() })
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { LocalFree(self.0) };
        }
    }
}

struct View(MEMORY_MAPPED_VIEW_ADDRESS);
unsafe impl Send for View {}
impl Drop for View {
    fn drop(&mut self) {
        unsafe { UnmapViewOfFile(self.0) };
    }
}

const BUFFER_SIZE: usize = 4096;
const TEXT_MAX: usize = BUFFER_SIZE - 4;

struct Objects {
    buffer_ready: Handle,
    data_ready: Handle,
    // Field order matters: the view must be unmapped before the section closes.
    view: View,
    _section: Handle,
    stop: Handle,
}

/// A running DBWIN reader. Dropping it stops the thread and releases the objects so
/// senders stop waiting immediately.
pub struct DbwinCapture {
    stop: Handle,
    thread: Option<JoinHandle<()>>,
}

impl DbwinCapture {
    /// Creates the DBWIN objects for `src` (`Local` or `Global`) and starts reading.
    pub fn start(src: Source, tx: BatchTx) -> Result<Self, CaptureError> {
        let prefix = match src {
            Source::Local => "",
            Source::Global => "Global\\",
            _ => panic!("DbwinCapture supports Local and Global only"),
        };
        let sd = SecurityDescriptor::new();
        let sa = sd.attributes();
        let create_event = |name: &str| -> Result<Handle, CaptureError> {
            let name = wide(&format!("{prefix}{name}"));
            let h = unsafe { CreateEventW(&sa, 0, 0, name.as_ptr()) };
            let err = last_error();
            let h = Handle::new(h).ok_or_else(|| os_error("CreateEvent"))?;
            if err == ERROR_ALREADY_EXISTS {
                return Err(CaptureError::AlreadyRunning);
            }
            Ok(h)
        };
        let buffer_ready = create_event("DBWIN_BUFFER_READY")?;
        let data_ready = create_event("DBWIN_DATA_READY")?;
        let name = wide(&format!("{prefix}DBWIN_BUFFER"));
        let section = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                &sa,
                PAGE_READWRITE,
                0,
                BUFFER_SIZE as u32,
                name.as_ptr(),
            )
        };
        let section = Handle::new(section).ok_or_else(|| os_error("CreateFileMapping"))?;
        let view = unsafe { MapViewOfFile(section.raw(), FILE_MAP_READ, 0, 0, 0) };
        if view.Value.is_null() {
            return Err(os_error("MapViewOfFile"));
        }
        let view = View(view);
        let stop = Handle::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
            .ok_or_else(|| os_error("CreateEvent"))?;
        let objects = Objects {
            buffer_ready,
            data_ready,
            view,
            _section: section,
            stop: dup(&stop)?,
        };
        let thread = std::thread::Builder::new()
            .name(format!("dbwin-{}", src.tag()))
            .spawn(move || reader(src, objects, tx))
            .map_err(|_| CaptureError::Os("spawn", 0))?;
        Ok(DbwinCapture {
            stop,
            thread: Some(thread),
        })
    }
}

fn dup(h: &Handle) -> Result<Handle, CaptureError> {
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut out = std::ptr::null_mut();
    let ok = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            h.raw(),
            GetCurrentProcess(),
            &mut out,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(os_error("DuplicateHandle"));
    }
    Handle::new(out).ok_or(CaptureError::Os("DuplicateHandle", 0))
}

impl Drop for DbwinCapture {
    fn drop(&mut self) {
        unsafe { SetEvent(self.stop.raw()) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn reader(src: Source, o: Objects, tx: BatchTx) {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    let waits = [o.stop.raw(), o.data_ready.raw()];
    let base = o.view.0.Value as *const u8;
    let mut batch = RawBatch::new(src);
    let mut resolver = ProcResolver::new();
    let mut last_sweep = Instant::now();

    unsafe { SetEvent(o.buffer_ready.raw()) };
    loop {
        let timeout = if batch.is_empty() {
            SWEEP_EVERY.as_millis() as u32
        } else {
            0
        };
        let r = unsafe { WaitForMultipleObjects(2, waits.as_ptr(), 0, timeout) };
        if r == WAIT_OBJECT_0 + 1 {
            let t = time::now();
            // SAFETY: the view is 4096 readable bytes for the lifetime of `o`. Other
            // processes may write it concurrently only by violating the protocol; the
            // worst case is garbled text, never out-of-bounds access.
            let (pid, text) = unsafe {
                let pid = (base as *const u32).read_volatile();
                let text = std::slice::from_raw_parts(base.add(4), TEXT_MAX);
                (pid, text)
            };
            let len = text.iter().position(|&b| b == 0).unwrap_or(TEXT_MAX);
            batch.push(t, pid, &text[..len]);
            unsafe { SetEvent(o.buffer_ready.raw()) };
            if let Some(name) = resolver.observe(pid) {
                let at = batch.items.len() as u32 - 1;
                batch.names.push(NewName { at, pid, name });
            }
            if batch.items.len() >= MAX_BATCH && !send(&tx, &mut batch, src) {
                break;
            }
        } else if r == WAIT_TIMEOUT {
            if !batch.is_empty() && !send(&tx, &mut batch, src) {
                break;
            }
            if last_sweep.elapsed() >= SWEEP_EVERY {
                resolver.sweep();
                last_sweep = Instant::now();
            }
        } else {
            // Stop requested (WAIT_OBJECT_0) or a wait failure.
            break;
        }
    }
    if !batch.is_empty() {
        let _ = tx.send(Input::Batch(batch));
    }
}

#[inline]
pub(crate) fn send(tx: &BatchTx, batch: &mut RawBatch, src: Source) -> bool {
    tx.send(Input::Batch(std::mem::replace(batch, RawBatch::new(src))))
        .is_ok()
}
