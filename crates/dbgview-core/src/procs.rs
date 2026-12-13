//! PID → process name resolution that survives PID reuse and short-lived processes.
//!
//! On first sight of a PID the capture thread opens the process right away (the sender
//! has just written to the buffer, so it is almost always still alive) and keeps the
//! handle. An open handle keeps the PID from being recycled, so every later message with
//! that PID belongs to the same process. Exited processes are released after a grace
//! period; the next message with the PID then resolves the new owner.

use std::ffi::c_void;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    WaitForSingleObject,
};

use crate::hash::IdMap;
use crate::win::{Handle, ntdll_proc};

const SYNCHRONIZE: u32 = 0x0010_0000;
/// How long an exited process stays pinned (messages may still be queued).
const EXIT_GRACE: Duration = Duration::from_secs(3);
/// Re-resolution interval for processes we could not open (no pin, PID may be reused).
const UNPINNED_TTL: Duration = Duration::from_secs(2);

struct Pin {
    handle: Option<Handle>,
    /// Exit observation time (pinned) or resolution time (unpinned).
    mark: Option<Instant>,
}

#[derive(Default)]
pub struct ProcResolver {
    pins: IdMap<u32, Pin>,
}

impl ProcResolver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the image name when `pid` is new (or its previous owner is gone).
    #[inline]
    pub fn observe(&mut self, pid: u32) -> Option<Box<str>> {
        if let Some(pin) = self.pins.get(&pid) {
            match (&pin.handle, pin.mark) {
                (Some(_), _) => return None,
                (None, Some(at)) if at.elapsed() < UNPINNED_TTL => return None,
                _ => {}
            }
        }
        Some(self.resolve(pid))
    }

    #[cold]
    fn resolve(&mut self, pid: u32) -> Box<str> {
        let handle = match pid {
            0 | 4 => None,
            _ => Handle::new(unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid)
            }),
        };
        let name = match pid {
            0 => Some("Idle".to_owned()),
            4 => Some("System".to_owned()),
            _ => handle
                .as_ref()
                .and_then(|h| name_from_handle(h.raw()))
                .or_else(|| image_name(pid)),
        };
        let mark = if handle.is_some() {
            None
        } else {
            Some(Instant::now())
        };
        self.pins.insert(pid, Pin { handle, mark });
        name.unwrap_or_else(|| "<unknown>".to_owned())
            .into_boxed_str()
    }

    /// Releases pins of processes that exited more than [`EXIT_GRACE`] ago.
    pub fn sweep(&mut self) {
        let now = Instant::now();
        self.pins.retain(|_, pin| match &pin.handle {
            Some(h) => {
                if let Some(at) = pin.mark {
                    return now.duration_since(at) < EXIT_GRACE;
                }
                if unsafe { WaitForSingleObject(h.raw(), 0) } == WAIT_OBJECT_0 {
                    pin.mark = Some(now);
                }
                true
            }
            None => pin
                .mark
                .is_some_and(|at| now.duration_since(at) < UNPINNED_TTL),
        });
    }
}

fn file_name(path: &[u16]) -> String {
    let start = path
        .iter()
        .rposition(|&c| c == b'\\' as u16)
        .map_or(0, |i| i + 1);
    String::from_utf16_lossy(&path[start..])
}

fn name_from_handle(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let ok =
        unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) };
    (ok != 0 && len > 0).then(|| file_name(&buf[..len as usize]))
}

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *mut u16,
}

#[repr(C)]
struct SystemProcessIdInformation {
    process_id: usize,
    image_name: UnicodeString,
}

type NtQuerySystemInformation = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;
const SYSTEM_PROCESS_ID_INFORMATION: u32 = 88;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

static NT_QSI: LazyLock<Option<NtQuerySystemInformation>> = LazyLock::new(|| {
    ntdll_proc(b"NtQuerySystemInformation\0")
        .map(|p| unsafe { std::mem::transmute::<*const c_void, NtQuerySystemInformation>(p) })
});

/// Image name of any process by PID without opening it (works across users and
/// integrity levels, no privileges needed). Fails once the process is gone.
pub fn image_name(pid: u32) -> Option<String> {
    let qsi = (*NT_QSI)?;
    let mut buf = vec![0u16; 512];
    loop {
        let mut info = SystemProcessIdInformation {
            process_id: pid as usize,
            image_name: UnicodeString {
                length: 0,
                maximum_length: (buf.len() * 2).min(u16::MAX as usize) as u16,
                buffer: buf.as_mut_ptr(),
            },
        };
        let status = unsafe {
            qsi(
                SYSTEM_PROCESS_ID_INFORMATION,
                (&mut info as *mut SystemProcessIdInformation).cast(),
                size_of::<SystemProcessIdInformation>() as u32,
                std::ptr::null_mut(),
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH
            && (info.image_name.maximum_length as usize) > buf.len() * 2
        {
            buf.resize(info.image_name.maximum_length as usize / 2 + 1, 0);
            continue;
        }
        if status < 0 || info.image_name.length == 0 {
            return None;
        }
        return Some(file_name(&buf[..info.image_name.length as usize / 2]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_self_once_and_pins() {
        let me = std::process::id();
        let mut r = ProcResolver::new();
        let name = r.observe(me).expect("first sight resolves");
        assert!(name.to_ascii_lowercase().ends_with(".exe"), "{name}");
        assert!(r.observe(me).is_none(), "pinned pid must not re-resolve");
        r.sweep();
        assert!(
            r.observe(me).is_none(),
            "live process stays pinned after sweep"
        );
    }

    #[test]
    fn image_name_by_pid_matches_handle_path() {
        let me = std::process::id();
        let a = image_name(me).unwrap();
        let mut r = ProcResolver::new();
        assert_eq!(&*r.observe(me).unwrap(), a);
    }

    #[test]
    fn well_known_pids() {
        let mut r = ProcResolver::new();
        assert_eq!(&*r.observe(4).unwrap(), "System");
        assert_eq!(&*r.observe(0).unwrap(), "Idle");
    }
}
