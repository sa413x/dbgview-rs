//! Kernel `DbgPrint`/`DbgPrintEx` capture without a driver.
//!
//! A private system logger session (Windows 8+, `EVENT_TRACE_SYSTEM_LOGGER_MODE`) with
//! `EVENT_TRACE_FLAG_DBGPRINT` receives every debug print the kernel emits; it does not
//! collide with the global "NT Kernel Logger". Needs an elevated process.

use std::ffi::c_void;
use std::thread::JoinHandle;
use std::time::Instant;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_INVALID_PARAMETER, ERROR_SUCCESS,
};
use windows_sys::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_RECORD, EVENT_TRACE_CONTROL_STOP,
    EVENT_TRACE_FLAG_DBGPRINT, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EVENT_TRACE_SYSTEM_LOGGER_MODE, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE,
    ProcessTrace, QueryAllTracesW, StartTraceW, WNODE_FLAG_TRACED_GUID,
};
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use windows_sys::core::GUID;

use crate::capture::{
    BatchTx, CaptureError, Input, MAX_BATCH, NO_PID, RawBatch, SWEEP_EVERY, Source, send,
};
use crate::procs::ProcResolver;
use crate::win::{last_error, process_alive, wide};

/// `DebugPrint` MOF class (wmicore.mof); payload: `ComponentId:u32, Level:u32, char[]`.
const DEBUG_PRINT_GUID: GUID = GUID::from_u128(0x13976d09_a327_438c_950b_7f03192815c7);
const DEBUG_PRINT_OPCODE: u8 = 32;
const SESSION_PREFIX: &str = "dbgview-rs-kernel-";
/// `FlushTimer` in milliseconds (Windows 8+); absent from windows-sys.
const EVENT_TRACE_USE_MS_FLUSH_TIMER: u32 = 0x10;
const INVALID_PROCESSTRACE_HANDLE: u64 = u64::MAX;
const NAME_CHARS: usize = 1024;

#[inline]
fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

/// EVENT_TRACE_PROPERTIES followed by room for the logger and log file names.
struct Properties {
    buf: Vec<u64>,
}

impl Properties {
    fn new() -> Self {
        let bytes = size_of::<EVENT_TRACE_PROPERTIES>() + 2 * NAME_CHARS * 2;
        let mut p = Properties {
            buf: vec![0u64; bytes.div_ceil(8)],
        };
        let size = (p.buf.len() * 8) as u32;
        let props = p.get();
        props.Wnode.BufferSize = size;
        props.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        p
    }

    fn get(&mut self) -> &mut EVENT_TRACE_PROPERTIES {
        // SAFETY: the buffer is 8-aligned and larger than the struct.
        unsafe { &mut *(self.buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES) }
    }

    fn ptr(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES
    }

    /// Layout for ControlTrace/QueryAllTraces, which write both names back.
    fn for_control() -> Self {
        let mut p = Self::new();
        p.get().LogFileNameOffset = (size_of::<EVENT_TRACE_PROPERTIES>() + NAME_CHARS * 2) as u32;
        p
    }

    fn logger_name(&mut self) -> String {
        let off = self.get().LoggerNameOffset as usize;
        let base = self.buf.as_ptr() as *const u8;
        // SAFETY: offset and NAME_CHARS lie inside the buffer by construction.
        let name = unsafe { std::slice::from_raw_parts(base.add(off) as *const u16, NAME_CHARS) };
        crate::win::from_wide(name)
    }
}

fn stop_session(name: &str) -> u32 {
    let wname = wide(name);
    let mut p = Properties::for_control();
    unsafe {
        ControlTraceW(
            CONTROLTRACE_HANDLE { Value: 0 },
            wname.as_ptr(),
            p.ptr(),
            EVENT_TRACE_CONTROL_STOP,
        )
    }
}

/// Real-time sessions outlive their process and system logger slots are scarce (8):
/// stop sessions left behind by crashed or killed instances.
fn stop_stale_sessions() {
    const MAX: usize = 64;
    let mut props: Vec<Properties> = (0..MAX).map(|_| Properties::for_control()).collect();
    let mut ptrs: Vec<*mut EVENT_TRACE_PROPERTIES> = props.iter_mut().map(|p| p.ptr()).collect();
    let mut count = 0u32;
    let err = unsafe { QueryAllTracesW(ptrs.as_mut_ptr(), MAX as u32, &mut count) };
    if err != ERROR_SUCCESS && err != windows_sys::Win32::Foundation::ERROR_MORE_DATA {
        return;
    }
    let me = unsafe { GetCurrentProcessId() };
    for p in props.iter_mut().take(count as usize) {
        let name = p.logger_name();
        let Some(pid) = name
            .strip_prefix(SESSION_PREFIX)
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid != me && !process_alive(pid) {
            stop_session(&name);
        }
    }
}

struct Ctx {
    tx: BatchTx,
    batch: RawBatch,
    resolver: ProcResolver,
    last_sweep: Instant,
    closed: bool,
}

impl Ctx {
    fn flush(&mut self) {
        if !self.batch.is_empty()
            && !self.closed
            && !send(&self.tx, &mut self.batch, Source::Kernel)
        {
            self.closed = true;
        }
        if self.last_sweep.elapsed() >= SWEEP_EVERY {
            self.resolver.sweep();
            self.last_sweep = Instant::now();
        }
    }
}

unsafe extern "system" fn on_event(rec: *mut EVENT_RECORD) {
    // SAFETY: ETW passes a valid record; UserContext is the Ctx registered in start().
    let rec = unsafe { &*rec };
    let h = &rec.EventHeader;
    if !guid_eq(&h.ProviderId, &DEBUG_PRINT_GUID) || h.EventDescriptor.Opcode != DEBUG_PRINT_OPCODE
    {
        return;
    }
    let len = rec.UserDataLength as usize;
    if len <= 8 || rec.UserData.is_null() {
        return;
    }
    let ctx = unsafe { &mut *(rec.UserContext as *mut Ctx) };
    let data = unsafe { std::slice::from_raw_parts((rec.UserData as *const u8).add(8), len - 8) };
    let text = &data[..data.iter().position(|&b| b == 0).unwrap_or(data.len())];
    // NO_PID is the "not available" value ETW uses too.
    let pid = h.ProcessId;
    if pid != NO_PID
        && let Some(name) = ctx.resolver.observe(pid)
    {
        ctx.batch.name(pid, name);
    }
    ctx.batch.push(h.TimeStamp as u64, pid, text);
    if ctx.batch.items.len() >= MAX_BATCH {
        ctx.flush();
    }
}

unsafe extern "system" fn on_buffer(log: *mut EVENT_TRACE_LOGFILEW) -> u32 {
    // Called after each delivered buffer: the natural batch boundary.
    let ctx = unsafe { &mut *((*log).Context as *mut Ctx) };
    ctx.flush();
    1
}

struct SendPtr(*mut Ctx);
unsafe impl Send for SendPtr {}

/// A running kernel debug print session. Dropping it stops the session.
pub struct EtwCapture {
    session: String,
    trace: u64,
    thread: Option<JoinHandle<()>>,
}

impl EtwCapture {
    pub fn start(tx: BatchTx) -> Result<Self, CaptureError> {
        stop_stale_sessions();
        let me = unsafe { GetCurrentProcessId() };
        let session = format!("{SESSION_PREFIX}{me}");
        let wsession = wide(&session);

        let mut ctrl = CONTROLTRACE_HANDLE { Value: 0 };
        let mut err = ERROR_SUCCESS;
        // Prefer a 100 ms flush timer for low latency; fall back to the 1 s minimum.
        for (extra_mode, flush) in [(EVENT_TRACE_USE_MS_FLUSH_TIMER, 100u32), (0, 1)] {
            for _attempt in 0..2 {
                let mut p = Properties::new();
                let props = p.get();
                props.Wnode.Guid =
                    GUID::from_u128(0x6d1b7a3e_52c4_4f0e_9a57_000000000000 | me as u128);
                props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
                props.Wnode.ClientContext = 1; // QPC timestamps
                props.BufferSize = 64; // KiB
                props.MinimumBuffers = 4;
                props.MaximumBuffers = 64;
                props.FlushTimer = flush;
                props.LogFileMode =
                    EVENT_TRACE_REAL_TIME_MODE | EVENT_TRACE_SYSTEM_LOGGER_MODE | extra_mode;
                props.EnableFlags = EVENT_TRACE_FLAG_DBGPRINT;
                err = unsafe { StartTraceW(&mut ctrl, wsession.as_ptr(), p.ptr()) };
                if err == ERROR_ALREADY_EXISTS {
                    // Our own session from an earlier capture in this process.
                    stop_session(&session);
                    continue;
                }
                break;
            }
            if err != ERROR_INVALID_PARAMETER {
                break;
            }
        }
        match err {
            ERROR_SUCCESS => {}
            ERROR_ACCESS_DENIED => return Err(CaptureError::AccessDenied),
            e => return Err(CaptureError::Os("StartTrace", e)),
        }

        let ctx = Box::into_raw(Box::new(Ctx {
            tx,
            batch: RawBatch::new(Source::Kernel),
            resolver: ProcResolver::new(),
            last_sweep: Instant::now(),
            closed: false,
        }));
        let mut name = wsession.clone();
        let mut log: EVENT_TRACE_LOGFILEW = unsafe { std::mem::zeroed() };
        log.LoggerName = name.as_mut_ptr();
        log.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        log.Anonymous2.EventRecordCallback = Some(on_event);
        log.BufferCallback = Some(on_buffer);
        log.Context = ctx as *mut c_void;
        let trace = unsafe { OpenTraceW(&mut log) }.Value;
        if trace == INVALID_PROCESSTRACE_HANDLE {
            let code = last_error();
            stop_session(&session);
            drop(unsafe { Box::from_raw(ctx) });
            return Err(CaptureError::Os("OpenTrace", code));
        }

        let ctx = SendPtr(ctx);
        let thread = std::thread::Builder::new()
            .name("etw-kernel".into())
            .spawn(move || {
                let ctx = ctx;
                let h = PROCESSTRACE_HANDLE { Value: trace };
                unsafe {
                    windows_sys::Win32::System::Threading::SetThreadPriority(
                        windows_sys::Win32::System::Threading::GetCurrentThread(),
                        windows_sys::Win32::System::Threading::THREAD_PRIORITY_HIGHEST,
                    );
                    ProcessTrace(&h, 1, std::ptr::null(), std::ptr::null());
                }
                // ProcessTrace returned: no more callbacks, the context is ours again.
                let ctx = unsafe { Box::from_raw(ctx.0) };
                if !ctx.batch.is_empty() && !ctx.closed {
                    let _ = ctx.tx.send(Input::Batch(ctx.batch));
                }
            });
        let thread = match thread {
            Ok(t) => t,
            Err(_) => {
                stop_session(&session);
                unsafe { CloseTrace(PROCESSTRACE_HANDLE { Value: trace }) };
                return Err(CaptureError::Os("spawn", 0));
            }
        };
        Ok(EtwCapture {
            session,
            trace,
            thread: Some(thread),
        })
    }
}

impl Drop for EtwCapture {
    fn drop(&mut self) {
        // Stopping the session makes ProcessTrace deliver the remaining buffers and return.
        stop_session(&self.session);
        unsafe { CloseTrace(PROCESSTRACE_HANDLE { Value: self.trace }) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
