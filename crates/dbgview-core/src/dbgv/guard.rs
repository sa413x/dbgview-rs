//! Guard process: removes the driver service when the program dies without doing it
//! (crash, Task Manager, killed console).
//!
//! It is the program's own executable started with [`ARG`]; binaries call
//! [`super::guard_entry`] first thing in `main`. The first stage only starts the real
//! guard and exits, so the guard has no live parent: ending the program's process tree
//! (Task Manager's "End task" ends the whole group) does not reach it. It also breaks
//! away from the program's job when the job allows it. The only handle it inherits is
//! a synchronize handle to the program.

use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{DuplicateHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    PROCESS_SYNCHRONIZE, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::win::{Handle, wide};

pub const ARG: &str = "--dbgv-guard";

static STARTED: OnceLock<bool> = OnceLock::new();

/// Starts this process's guard once; true when it is running.
pub(super) fn ensure() -> bool {
    *STARTED.get_or_init(|| {
        let me = unsafe { GetCurrentProcess() };
        let mut h: HANDLE = std::ptr::null_mut();
        // Inheritable; waiting is all the guard does with it.
        if unsafe { DuplicateHandle(me, me, me, &mut h, PROCESS_SYNCHRONIZE, 1, 0) } == 0 {
            return false;
        }
        let Some(own) = Handle::new(h) else {
            return false;
        };
        let Some(stage1) = spawn(own.raw(), 1) else {
            return false;
        };
        let mut code = 1u32;
        unsafe {
            WaitForSingleObject(stage1.raw(), 5000) == WAIT_OBJECT_0
                && GetExitCodeProcess(stage1.raw(), &mut code) != 0
                && code == 0
        }
    })
}

/// Starts `<this exe> --dbgv-guard <handle> <stage>` inheriting only `handle`.
fn spawn(handle: HANDLE, stage: u32) -> Option<Handle> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = wide(&format!(
        "\"{}\" {ARG} {} {stage}",
        exe.display(),
        handle as usize
    ));
    unsafe {
        let mut size = 0usize;
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        let mut list = vec![0u64; size.div_ceil(8)];
        let attrs = list.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(attrs, 1, 0, &mut size) == 0 {
            return None;
        }
        let inherit = [handle];
        let mut child = None;
        if UpdateProcThreadAttribute(
            attrs,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherit.as_ptr().cast(),
            size_of::<HANDLE>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) != 0
        {
            let mut si: STARTUPINFOEXW = std::mem::zeroed();
            si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            si.lpAttributeList = attrs;
            let base = EXTENDED_STARTUPINFO_PRESENT | DETACHED_PROCESS;
            // Breakaway fails when the job forbids it; then stay in the job.
            for flags in [base | CREATE_BREAKAWAY_FROM_JOB, base] {
                let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
                if CreateProcessW(
                    std::ptr::null(),
                    cmd.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1,
                    flags,
                    std::ptr::null(),
                    std::ptr::null(),
                    &si.StartupInfo,
                    &mut pi,
                ) != 0
                {
                    drop(Handle::new(pi.hThread));
                    child = Handle::new(pi.hProcess);
                    break;
                }
            }
        }
        DeleteProcThreadAttributeList(attrs);
        child
    }
}

/// Runs the guard when this process was started as one; its exit code.
pub(super) fn run() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(ARG) {
        return None;
    }
    let (Some(handle), Some(stage)) = (
        args.next().and_then(|h| h.parse::<usize>().ok()),
        args.next().and_then(|s| s.parse::<u32>().ok()),
    ) else {
        return Some(2);
    };
    let owner = handle as HANDLE;
    Some(if stage == 1 {
        // Hand over to a process whose parent (this one) is gone in a moment.
        if spawn(owner, 2).is_some() { 0 } else { 1 }
    } else {
        unsafe { WaitForSingleObject(owner, INFINITE) };
        super::install::cleanup_stale();
        0
    })
}
