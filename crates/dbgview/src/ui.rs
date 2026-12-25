//! Small Win32 UI helpers.

use std::cell::RefCell;
use std::path::PathBuf;

use dbgview_core::win::{from_wide, wide};
use windows_sys::Win32::Foundation::{GlobalFree, HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CreateFontIndirectW, CreateSolidBrush, DEFAULT_CHARSET, DeleteObject,
    FW_NORMAL, GetDC, GetTextFaceW, GetTextMetricsW, HBRUSH, HFONT, LOGFONTW, ReleaseDC,
    SelectObject, TEXTMETRICW,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
    OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MESSAGEBOX_STYLE, MessageBoxW};

pub const APP_NAME: &str = "DebugView-rs";

#[inline]
pub fn scale(v: i32, dpi: u32) -> i32 {
    (v as i64 * dpi as i64 / 96) as i32
}

#[inline]
pub fn loword(v: usize) -> u16 {
    v as u16
}

#[inline]
pub fn hiword(v: usize) -> u16 {
    (v >> 16) as u16
}

pub fn message_box(owner: HWND, text: &str, style: MESSAGEBOX_STYLE) -> i32 {
    let t = wide(text);
    let c = wide(APP_NAME);
    unsafe { MessageBoxW(owner, t.as_ptr(), c.as_ptr(), style) }
}

pub fn rect_h(r: &RECT) -> i32 {
    r.bottom - r.top
}

thread_local! {
    static BRUSHES: RefCell<Vec<(u32, HBRUSH)>> = const { RefCell::new(Vec::new()) };
}

/// Solid brush for a COLORREF, cached on the UI thread. Valid until the cache refills
/// (more than 64 colors), so use it right away rather than keeping it.
pub fn brush(color: u32) -> HBRUSH {
    BRUSHES.with_borrow_mut(|b| {
        if let Some(&(_, h)) = b.iter().find(|(c, _)| *c == color) {
            return h;
        }
        if b.len() > 64 {
            for (_, old) in b.drain(..) {
                unsafe { DeleteObject(old) };
            }
        }
        let h = unsafe { CreateSolidBrush(color) };
        b.push((color, h));
        h
    })
}

/// Font metrics needed for layout.
#[derive(Clone, Copy, Default)]
pub struct Metrics {
    pub height: i32,
    pub ave_width: i32,
}

/// Creates a font; returns the face actually used (GDI substitutes missing faces).
pub fn create_font(face: &str, pt: i32, dpi: u32) -> (HFONT, String, Metrics) {
    let mut lf: LOGFONTW = unsafe { std::mem::zeroed() };
    lf.lfHeight = -(pt * dpi as i32 / 72);
    lf.lfWeight = FW_NORMAL as i32;
    lf.lfCharSet = DEFAULT_CHARSET;
    lf.lfQuality = CLEARTYPE_QUALITY;
    for (dst, src) in lf.lfFaceName.iter_mut().zip(face.encode_utf16().take(31)) {
        *dst = src;
    }
    let font = unsafe { CreateFontIndirectW(&lf) };
    let mut m = Metrics::default();
    let actual;
    unsafe {
        let dc = GetDC(std::ptr::null_mut());
        let old = SelectObject(dc, font);
        let mut tm: TEXTMETRICW = std::mem::zeroed();
        GetTextMetricsW(dc, &mut tm);
        m.height = tm.tmHeight;
        m.ave_width = tm.tmAveCharWidth.max(1);
        let mut buf = [0u16; 64];
        let n = GetTextFaceW(dc, buf.len() as i32, buf.as_mut_ptr());
        actual = from_wide(&buf[..n.max(0) as usize]);
        SelectObject(dc, old);
        ReleaseDC(std::ptr::null_mut(), dc);
    }
    (font, actual, m)
}

/// First installed face of `candidates` (falls back to the last one).
pub fn pick_face(candidates: &[&str]) -> String {
    for &c in candidates {
        let (f, actual, _) = create_font(c, 9, 96);
        unsafe { DeleteObject(f) };
        if actual.eq_ignore_ascii_case(c) {
            return c.to_owned();
        }
    }
    candidates.last().copied().unwrap_or("Consolas").to_owned()
}

pub fn set_clipboard_text(owner: HWND, text: &str) -> bool {
    let w: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        let mut ok = false;
        if !mem.is_null() {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                GlobalUnlock(mem);
                ok = !SetClipboardData(CF_UNICODETEXT as u32, mem).is_null();
            }
            if !ok {
                GlobalFree(mem);
            }
        }
        CloseClipboard();
        ok
    }
}

/// `flags` are added to the common `OFN_*` ones; `filter` is pairs of (description, pattern).
fn file_dialog(
    owner: HWND,
    save: bool,
    flags: u32,
    title: Option<&str>,
    filter: &[(&str, &str)],
    def_ext: &str,
    initial: Option<&str>,
) -> Option<PathBuf> {
    let mut f: Vec<u16> = Vec::new();
    for (d, p) in filter {
        f.extend(d.encode_utf16().chain(Some(0)));
        f.extend(p.encode_utf16().chain(Some(0)));
    }
    f.push(0);
    let mut file = vec![0u16; 32 * 1024];
    if let Some(init) = initial {
        for (d, s) in file.iter_mut().zip(init.encode_utf16().take(32 * 1024 - 1)) {
            *d = s;
        }
    }
    let ext = wide(def_ext);
    let title = title.map(wide);
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = f.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.lpstrFile = file.as_mut_ptr();
    ofn.nMaxFile = file.len() as u32;
    ofn.lpstrDefExt = ext.as_ptr();
    ofn.lpstrTitle = title.as_ref().map_or(std::ptr::null(), |t| t.as_ptr());
    ofn.Flags = OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST | flags;
    let ok = unsafe {
        if save {
            GetSaveFileNameW(&mut ofn)
        } else {
            GetOpenFileNameW(&mut ofn)
        }
    };
    (ok != 0).then(|| PathBuf::from(from_wide(&file)))
}

pub const LOG_FILTER: &[(&str, &str)] = &[
    ("Log files (*.log;*.txt)", "*.log;*.txt"),
    ("All files (*.*)", "*.*"),
];

pub fn open_file_dialog(owner: HWND) -> Option<PathBuf> {
    file_dialog(
        owner,
        false,
        OFN_FILEMUSTEXIST,
        None,
        LOG_FILTER,
        "log",
        None,
    )
}

pub fn save_file_dialog(owner: HWND, initial: Option<&str>) -> Option<PathBuf> {
    file_dialog(
        owner,
        true,
        OFN_OVERWRITEPROMPT,
        None,
        LOG_FILTER,
        "log",
        initial,
    )
}

/// Where to log to. Logging appends, so an existing file raises no overwrite question.
pub fn log_file_dialog(owner: HWND) -> Option<PathBuf> {
    let title = "Log to File (appends to an existing file)";
    file_dialog(owner, true, 0, Some(title), LOG_FILTER, "log", None)
}

/// `1234567` → `1,234,567`.
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn thousands_groups_digits() {
        assert_eq!(super::thousands(0), "0");
        assert_eq!(super::thousands(999), "999");
        assert_eq!(super::thousands(1000), "1,000");
        assert_eq!(super::thousands(1234567), "1,234,567");
    }
}
