//! "Verbose kernel output": enable every level of every kernel debug print component
//! (`Kd_*_Mask`), remembering the previous masks so they can be restored.

use std::ffi::c_void;
use std::sync::LazyLock;

use crate::win::{enable_privilege, ntdll_proc};

type NtSetDebugFilterState = unsafe extern "system" fn(u32, u32, u8) -> i32;
type NtQueryDebugFilterState = unsafe extern "system" fn(u32, u32) -> i32;

struct Api {
    set: NtSetDebugFilterState,
    query: NtQueryDebugFilterState,
}

static API: LazyLock<Option<Api>> = LazyLock::new(|| unsafe {
    let set = ntdll_proc(b"NtSetDebugFilterState\0")?;
    let query = ntdll_proc(b"NtQueryDebugFilterState\0")?;
    Some(Api {
        set: std::mem::transmute::<*const c_void, NtSetDebugFilterState>(set),
        query: std::mem::transmute::<*const c_void, NtQueryDebugFilterState>(query),
    })
});

/// Upper bound on component ids; the real table ends earlier (query fails past it).
const MAX_COMPONENTS: u32 = 1024;

/// Active verbose mode; restores the saved masks on drop.
pub struct VerboseKernel {
    saved: Vec<u32>,
}

impl VerboseKernel {
    pub fn enable() -> Result<Self, String> {
        let api = API.as_ref().ok_or("NtSetDebugFilterState is unavailable")?;
        if !enable_privilege("SeDebugPrivilege") {
            return Err("SeDebugPrivilege is required (run as administrator)".into());
        }
        let mut saved = Vec::new();
        'components: for comp in 0..MAX_COMPONENTS {
            let mut mask = 0u32;
            for level in 0..32 {
                match unsafe { (api.query)(comp, level) } {
                    0 => {}
                    1 => mask |= 1 << level,
                    _ => break 'components, // STATUS_INVALID_PARAMETER: end of the table
                }
            }
            saved.push(mask);
        }
        if saved.is_empty() {
            return Err("NtQueryDebugFilterState failed".into());
        }
        let this = VerboseKernel { saved };
        for comp in 0..this.saved.len() as u32 {
            // Levels above 31 are interpreted as a mask.
            let status = unsafe { (api.set)(comp, 0xFFFF_FFFF, 1) };
            if status < 0 {
                return Err(format!(
                    "NtSetDebugFilterState failed: 0x{:08X}",
                    status as u32
                ));
            }
        }
        Ok(this)
    }
}

impl Drop for VerboseKernel {
    fn drop(&mut self) {
        let Some(api) = API.as_ref() else { return };
        for (comp, &mask) in self.saved.iter().enumerate() {
            for level in 0..32 {
                if mask & (1 << level) == 0 {
                    unsafe { (api.set)(comp as u32, level, 0) };
                }
            }
        }
    }
}
