//! Modal dialogs built from in-memory templates (no resource compiler).

use std::cell::{Cell, RefCell, UnsafeCell};

use dbgview_core::filter::{Colors, FilterSet, Highlight, Matcher};
use dbgview_core::win::{from_wide, wide};
use windows_sys::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, COLOR_BTNSHADOW, CreateFontIndirectW, CreateSolidBrush, DeleteObject,
    DrawFocusRect, FillRect, FrameRect, GetObjectW, GetSysColorBrush, HFONT, InflateRect,
    InvalidateRect, LOGFONTW,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::Dialogs::{
    CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW,
};
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DLGTEMPLATE, DialogBoxIndirectParamW, EndDialog, GWLP_USERDATA, GetDlgItem, GetDlgItemTextW,
    GetWindowLongPtrW, IDCANCEL, IDOK, MB_ICONWARNING, MB_OK, SendMessageW, SetDlgItemTextW,
    SetWindowLongPtrW, WM_COMMAND, WM_DRAWITEM, WM_GETFONT, WM_INITDIALOG, WM_SETFONT,
};

use crate::dark;
use crate::settings::{HIGHLIGHTS, PALETTE};
use crate::ui::{brush, loword, message_box};

const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_POPUP: u32 = 0x8000_0000;
const WS_CAPTION: u32 = 0x00C0_0000;
const WS_SYSMENU: u32 = 0x0008_0000;
const WS_BORDER: u32 = 0x0080_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const DS_SETFONT: u32 = 0x40;
const DS_MODALFRAME: u32 = 0x80;
const DS_CENTER: u32 = 0x0800;
const ES_AUTOHSCROLL: u32 = 0x80;
const ES_READONLY: u32 = 0x800;
const ES_NUMBER: u32 = 0x2000;
const BS_DEFPUSHBUTTON: u32 = 0x1;
const BS_OWNERDRAW: u32 = 0xB;
const SS_LEFT: u32 = 0;

const BUTTON: u16 = 0x80;
const EDIT: u16 = 0x81;
const STATIC: u16 = 0x82;
const NO_ID: u16 = 0xFFFF;

/// DLGTEMPLATE builder; units are dialog units.
struct Template {
    w: Vec<u16>,
    count_at: usize,
}

impl Template {
    fn new(title: &str, cx: i16, cy: i16) -> Self {
        let mut t = Template {
            w: Vec::new(),
            count_at: 0,
        };
        t.u32(DS_SETFONT | DS_MODALFRAME | DS_CENTER | WS_POPUP | WS_CAPTION | WS_SYSMENU);
        t.u32(0);
        t.count_at = t.w.len();
        t.w.push(0);
        t.w.extend([0, 0, cx as u16, cy as u16]);
        t.w.extend([0, 0]); // no menu, default class
        t.str(title);
        t.w.push(9);
        t.str("Segoe UI");
        t
    }

    fn u32(&mut self, v: u32) {
        self.w.extend([v as u16, (v >> 16) as u16]);
    }

    fn str(&mut self, s: &str) {
        self.w.extend(s.encode_utf16().chain(Some(0)));
    }

    #[allow(clippy::too_many_arguments)]
    fn item(
        &mut self,
        class: u16,
        text: &str,
        id: u16,
        x: i16,
        y: i16,
        cx: i16,
        cy: i16,
        style: u32,
    ) -> &mut Self {
        if !self.w.len().is_multiple_of(2) {
            self.w.push(0); // DWORD alignment
        }
        self.u32(style | WS_CHILD | WS_VISIBLE);
        self.u32(0);
        self.w
            .extend([x as u16, y as u16, cx as u16, cy as u16, id, 0xFFFF, class]);
        self.str(text);
        self.w.push(0); // no creation data
        self.w[self.count_at] += 1;
        self
    }

    fn label(&mut self, text: &str, x: i16, y: i16, cx: i16, cy: i16) -> &mut Self {
        self.item(STATIC, text, NO_ID, x, y, cx, cy, SS_LEFT)
    }

    fn edit(&mut self, id: u16, x: i16, y: i16, cx: i16, extra: u32) -> &mut Self {
        self.item(
            EDIT,
            "",
            id,
            x,
            y,
            cx,
            13,
            ES_AUTOHSCROLL | WS_BORDER | WS_TABSTOP | extra,
        )
    }

    fn button(&mut self, text: &str, id: u16, x: i16, y: i16, cx: i16, default: bool) -> &mut Self {
        self.item(
            BUTTON,
            text,
            id,
            x,
            y,
            cx,
            14,
            WS_TABSTOP | if default { BS_DEFPUSHBUTTON } else { 0 },
        )
    }

    fn run<S>(
        &self,
        owner: HWND,
        proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> isize,
        state: &S,
    ) -> isize {
        let mut aligned = vec![0u32; self.w.len().div_ceil(2)];
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.w.as_ptr(),
                aligned.as_mut_ptr() as *mut u16,
                self.w.len(),
            );
            DialogBoxIndirectParamW(
                GetModuleHandleW(std::ptr::null()),
                aligned.as_ptr() as *const DLGTEMPLATE,
                owner,
                Some(proc),
                state as *const S as LPARAM,
            )
        }
    }
}

unsafe fn state<'a, S>(dlg: HWND) -> Option<&'a S> {
    let p = unsafe { GetWindowLongPtrW(dlg, GWLP_USERDATA) } as *const S;
    unsafe { p.as_ref() }
}

fn get_text(dlg: HWND, id: u16) -> String {
    let mut buf = vec![0u16; 8192];
    let n = unsafe { GetDlgItemTextW(dlg, id as i32, buf.as_mut_ptr(), buf.len() as i32) };
    from_wide(&buf[..n as usize])
}

fn set_text(dlg: HWND, id: u16, text: &str) {
    let w = wide(text);
    unsafe { SetDlgItemTextW(dlg, id as i32, w.as_ptr()) };
}

// ---- Filter / Highlight ----------------------------------------------------------------

/// Editable filter configuration (mirrors the settings).
#[derive(Clone, Debug, Default)]
pub struct FilterEdit {
    pub include: String,
    pub exclude: String,
    pub highlights: [(String, u32); HIGHLIGHTS],
}

/// Readable text on a highlight background.
pub fn text_on(bg: u32) -> u32 {
    let (r, g, b) = (bg & 0xFF, (bg >> 8) & 0xFF, (bg >> 16) & 0xFF);
    if r * 299 + g * 587 + b * 114 < 128_000 {
        0x00FF_FFFF
    } else {
        0x001E_1E1E
    }
}

/// Field index of the failing pattern (0 include, 1 exclude, 2.. highlights) and error.
pub fn compile(e: &FilterEdit) -> Result<FilterSet, (usize, String)> {
    let include = Matcher::compile(&e.include).map_err(|m| (0, m))?;
    let exclude = Matcher::compile(&e.exclude).map_err(|m| (1, m))?;
    let mut highlights = Vec::new();
    for (i, (pat, bg)) in e.highlights.iter().enumerate() {
        if let Some(matcher) = Matcher::compile(pat).map_err(|m| (2 + i, m))? {
            highlights.push(Highlight {
                matcher,
                colors: Colors {
                    fg: text_on(*bg),
                    bg: *bg,
                },
            });
        }
    }
    Ok(FilterSet {
        include,
        exclude,
        highlights,
    })
}

const ID_INCLUDE: u16 = 101;
const ID_EXCLUDE: u16 = 102;
const ID_RESET: u16 = 103;
const ID_HL_EDIT: u16 = 110;
const ID_HL_COLOR: u16 = 120;

struct FilterState {
    init: FilterEdit,
    colors: Cell<[u32; HIGHLIGHTS]>,
    custom: UnsafeCell<[u32; 16]>,
    result: RefCell<Option<FilterEdit>>,
}

pub fn filter_dialog(owner: HWND, init: &FilterEdit) -> Option<FilterEdit> {
    let mut t = Template::new("Filter / Highlight", 310, 214);
    t.label("&Include:", 7, 9, 44, 9)
        .edit(ID_INCLUDE, 54, 7, 249, 0);
    t.label("E&xclude:", 7, 26, 44, 9)
        .edit(ID_EXCLUDE, 54, 24, 249, 0);
    t.label("&Highlight:", 7, 45, 44, 9);
    for i in 0..HIGHLIGHTS as u16 {
        let y = 43 + i as i16 * 17;
        t.item(
            BUTTON,
            "",
            ID_HL_COLOR + i,
            54,
            y,
            22,
            13,
            BS_OWNERDRAW | WS_TABSTOP,
        );
        t.edit(ID_HL_EDIT + i, 80, y, 223, 0);
    }
    t.label(
        "Separate patterns with ';'. Matching is case-insensitive substring; * and ? are \
         wildcards; /regex/ is a regular expression. Lines match on their text or process name.",
        7,
        150,
        296,
        28,
    );
    t.button("&Reset", ID_RESET, 7, 192, 54, false);
    t.button("OK", IDOK as u16, 195, 192, 52, true);
    t.button("Cancel", IDCANCEL as u16, 251, 192, 52, false);

    let st = FilterState {
        init: init.clone(),
        colors: Cell::new(std::array::from_fn(|i| init.highlights[i].1)),
        custom: UnsafeCell::new(
            PALETTE
                .iter()
                .copied()
                .chain([0x00FF_FFFF; 10])
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
        ),
        result: RefCell::new(None),
    };
    (t.run(owner, filter_proc, &st) == IDOK as isize)
        .then(|| st.result.take())
        .flatten()
}

unsafe extern "system" fn filter_proc(dlg: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    if let Some(b) = dark::dialog_ctlcolor(msg, wp, lp) {
        return b;
    }
    if msg == WM_INITDIALOG {
        dark::init_dialog(dlg);
        // `as _`: windows-sys maps this to `SetWindowLongW` (i32) on 32-bit targets.
        unsafe { SetWindowLongPtrW(dlg, GWLP_USERDATA, lp as _) };
        let st = unsafe { &*(lp as *const FilterState) };
        set_text(dlg, ID_INCLUDE, &st.init.include);
        set_text(dlg, ID_EXCLUDE, &st.init.exclude);
        for (i, (pat, _)) in st.init.highlights.iter().enumerate() {
            set_text(dlg, ID_HL_EDIT + i as u16, pat);
        }
        return 1;
    }
    let Some(st) = (unsafe { state::<FilterState>(dlg) }) else {
        return 0;
    };
    match msg {
        WM_COMMAND => {
            let id = loword(wp);
            match id {
                x if x == IDOK as u16 => {
                    let edit = FilterEdit {
                        include: get_text(dlg, ID_INCLUDE),
                        exclude: get_text(dlg, ID_EXCLUDE),
                        highlights: std::array::from_fn(|i| {
                            (get_text(dlg, ID_HL_EDIT + i as u16), st.colors.get()[i])
                        }),
                    };
                    match compile(&edit) {
                        Ok(_) => {
                            *st.result.borrow_mut() = Some(edit);
                            unsafe { EndDialog(dlg, IDOK as isize) };
                        }
                        Err((field, err)) => {
                            let ctl = match field {
                                0 => ID_INCLUDE,
                                1 => ID_EXCLUDE,
                                n => ID_HL_EDIT + (n - 2) as u16,
                            };
                            message_box(
                                dlg,
                                &format!("Invalid pattern:\n\n{err}"),
                                MB_OK | MB_ICONWARNING,
                            );
                            unsafe { SetFocus(GetDlgItem(dlg, ctl as i32)) };
                        }
                    }
                }
                x if x == IDCANCEL as u16 => unsafe {
                    EndDialog(dlg, IDCANCEL as isize);
                },
                ID_RESET => {
                    for id in [ID_INCLUDE, ID_EXCLUDE]
                        .into_iter()
                        .chain((0..HIGHLIGHTS as u16).map(|i| ID_HL_EDIT + i))
                    {
                        set_text(dlg, id, "");
                    }
                    st.colors.set(PALETTE);
                    for i in 0..HIGHLIGHTS as u16 {
                        unsafe {
                            InvalidateRect(
                                GetDlgItem(dlg, (ID_HL_COLOR + i) as i32),
                                std::ptr::null(),
                                1,
                            )
                        };
                    }
                }
                x if (ID_HL_COLOR..ID_HL_COLOR + HIGHLIGHTS as u16).contains(&x) => {
                    let i = (x - ID_HL_COLOR) as usize;
                    let mut cc: CHOOSECOLORW = unsafe { std::mem::zeroed() };
                    cc.lStructSize = size_of::<CHOOSECOLORW>() as u32;
                    cc.hwndOwner = dlg;
                    cc.rgbResult = st.colors.get()[i];
                    cc.lpCustColors = st.custom.get() as *mut u32;
                    cc.Flags = CC_RGBINIT | CC_FULLOPEN;
                    if unsafe { ChooseColorW(&mut cc) } != 0 {
                        let mut c = st.colors.get();
                        c[i] = cc.rgbResult;
                        st.colors.set(c);
                        unsafe { InvalidateRect(GetDlgItem(dlg, x as i32), std::ptr::null(), 1) };
                    }
                }
                _ => return 0,
            }
            1
        }
        WM_DRAWITEM => {
            let di = unsafe { &*(lp as *const DRAWITEMSTRUCT) };
            let i = di.CtlID.wrapping_sub(ID_HL_COLOR as u32) as usize;
            if i >= HIGHLIGHTS {
                return 0;
            }
            let mut rc = di.rcItem;
            let (face, frame) = if dark::enabled() {
                (brush(dark::CHROME), brush(dark::BORDER))
            } else {
                unsafe {
                    (
                        GetSysColorBrush(COLOR_BTNFACE),
                        GetSysColorBrush(COLOR_BTNSHADOW),
                    )
                }
            };
            unsafe {
                FillRect(di.hDC, &rc, face);
                InflateRect(&mut rc, -2, -2);
                let swatch = CreateSolidBrush(st.colors.get()[i]);
                FillRect(di.hDC, &rc, swatch);
                DeleteObject(swatch);
                FrameRect(di.hDC, &rc, frame);
                if di.itemState & ODS_FOCUS != 0 {
                    let mut f = di.rcItem;
                    InflateRect(&mut f, -1, -1);
                    DrawFocusRect(di.hDC, &f);
                }
            }
            1
        }
        _ => 0,
    }
}

// ---- Kernel driver setup ---------------------------------------------------------------

const ID_DRV_URL: u16 = 101;
const ID_DRV_EXTRACT: u16 = 102;

struct DriverState {
    mono: Cell<HFONT>,
}

/// Where the DebugView driver comes from; the link and command are selectable text.
pub fn driver_dialog(owner: HWND) {
    const W: i16 = 340;
    const CX: i16 = W - 14;
    let code = ES_READONLY | ES_AUTOHSCROLL | WS_BORDER | WS_TABSTOP;
    let mut t = Template::new("Kernel Driver Setup", W, 171);
    t.label(
        "Kernel capture uses the Sysinternals DebugView driver (dbgv.sys) when dbgv-rs.sys \
         lies next to DebugView-rs, and ETW otherwise. Lines captured through the driver have \
         no process id. DebugView-rs does not ship the driver; copy it out of your own \
         DebugView once.",
        7,
        7,
        CX,
        36,
    );
    t.label("1. Download DebugView:", 7, 47, CX, 9);
    t.item(EDIT, "", ID_DRV_URL, 7, 58, CX, 13, code);
    t.label("2. Copy the driver next to DebugView-rs:", 7, 77, CX, 9);
    t.item(EDIT, "", ID_DRV_EXTRACT, 7, 88, CX, 13, code);
    t.label(
        "While kernel capture runs, the driver is installed as the temporary service dbgv-rs. \
         It is removed when capture stops or DebugView-rs exits, and after a crash too. Only \
         one program can use the driver at a time, so Sysinternals DebugView cannot capture \
         kernel output while DebugView-rs does.",
        7,
        108,
        CX,
        36,
    );
    t.button("OK", IDOK as u16, W - 59, 150, 52, true);
    let st = DriverState {
        mono: Cell::new(std::ptr::null_mut()),
    };
    t.run(owner, driver_proc, &st);
    if !st.mono.get().is_null() {
        unsafe { DeleteObject(st.mono.get()) };
    }
}

unsafe extern "system" fn driver_proc(dlg: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    if let Some(b) = dark::dialog_ctlcolor(msg, wp, lp) {
        return b;
    }
    if msg == WM_INITDIALOG {
        dark::init_dialog(dlg);
        let st = unsafe { &*(lp as *const DriverState) };
        // Consolas at the dialog font's size.
        let ui = unsafe { SendMessageW(dlg, WM_GETFONT, 0, 0) } as HFONT;
        let mut lf: LOGFONTW = unsafe { std::mem::zeroed() };
        let size = size_of::<LOGFONTW>() as i32;
        if unsafe { GetObjectW(ui, size, (&mut lf as *mut LOGFONTW).cast()) } == size {
            let face: Vec<u16> = "Consolas".encode_utf16().collect();
            lf.lfFaceName = [0; 32];
            lf.lfFaceName[..face.len()].copy_from_slice(&face);
            st.mono.set(unsafe { CreateFontIndirectW(&lf) });
        }
        for (id, text) in [
            (ID_DRV_URL, dbgview_core::dbgv::DOWNLOAD_URL),
            (ID_DRV_EXTRACT, dbgview_core::dbgv::EXTRACT_COMMAND),
        ] {
            set_text(dlg, id, text);
            if !st.mono.get().is_null() {
                let edit = unsafe { GetDlgItem(dlg, id as i32) };
                unsafe { SendMessageW(edit, WM_SETFONT, st.mono.get() as usize, 0) };
            }
        }
        // Focus OK rather than selecting the first text field.
        unsafe { SetFocus(GetDlgItem(dlg, IDOK)) };
        return 0;
    }
    if msg == WM_COMMAND && matches!(loword(wp) as i32, IDOK | IDCANCEL) {
        unsafe { EndDialog(dlg, IDOK as isize) };
        return 1;
    }
    0
}

// ---- Log rotation --------------------------------------------------------------------

const ID_ROTATE: u16 = 101;
const ID_KEEP: u16 = 102;

struct RotationState {
    init: (u32, u32),
    result: Cell<Option<(u32, u32)>>,
}

/// Edits the log file size in MB (0: no rotation) and the number of old files to keep.
pub fn rotation_dialog(owner: HWND, current: (u32, u32)) -> Option<(u32, u32)> {
    let mut t = Template::new("Log Rotation", 220, 93);
    t.label("&Start a new file at (MB, 0 = never):", 7, 9, 130, 9)
        .edit(ID_ROTATE, 140, 7, 73, ES_NUMBER);
    t.label("Old files to &keep:", 7, 26, 130, 9)
        .edit(ID_KEEP, 140, 24, 73, ES_NUMBER);
    t.label(
        "A full app.log becomes app.1.log, the one before it app.2.log and so on.",
        7,
        45,
        206,
        18,
    );
    t.button("OK", IDOK as u16, 107, 72, 52, true);
    t.button("Cancel", IDCANCEL as u16, 162, 72, 52, false);
    let st = RotationState {
        init: current,
        result: Cell::new(None),
    };
    (t.run(owner, rotation_proc, &st) == IDOK as isize)
        .then(|| st.result.get())
        .flatten()
}

unsafe extern "system" fn rotation_proc(dlg: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    if let Some(b) = dark::dialog_ctlcolor(msg, wp, lp) {
        return b;
    }
    if msg == WM_INITDIALOG {
        dark::init_dialog(dlg);
        unsafe { SetWindowLongPtrW(dlg, GWLP_USERDATA, lp as _) };
        let st = unsafe { &*(lp as *const RotationState) };
        set_text(dlg, ID_ROTATE, &st.init.0.to_string());
        set_text(dlg, ID_KEEP, &st.init.1.to_string());
        return 1;
    }
    let Some(st) = (unsafe { state::<RotationState>(dlg) }) else {
        return 0;
    };
    if msg != WM_COMMAND {
        return 0;
    }
    match loword(wp) as i32 {
        IDOK => {
            let number = |id| get_text(dlg, id).trim().parse::<u32>().ok();
            let mb = number(ID_ROTATE).filter(|mb| *mb <= 1 << 20);
            let keep = number(ID_KEEP).filter(|n| (1..=1000).contains(n));
            let (field, text) = match (mb, keep) {
                (Some(mb), Some(keep)) => {
                    st.result.set(Some((mb, keep)));
                    unsafe { EndDialog(dlg, IDOK as isize) };
                    return 1;
                }
                (None, _) => (ID_ROTATE, "Enter a size between 0 and 1048576 MB."),
                (_, None) => (ID_KEEP, "Enter a number of files between 1 and 1000."),
            };
            message_box(dlg, text, MB_OK | MB_ICONWARNING);
            unsafe { SetFocus(GetDlgItem(dlg, field as i32)) };
        }
        IDCANCEL => unsafe {
            EndDialog(dlg, IDCANCEL as isize);
        },
        _ => return 0,
    }
    1
}

// ---- History limit -------------------------------------------------------------------

const ID_LIMIT: u16 = 101;

struct LimitState {
    init: u32,
    result: Cell<Option<u32>>,
}

pub fn limit_dialog(owner: HWND, current_mb: u32) -> Option<u32> {
    let mut t = Template::new("History Limit", 220, 76);
    t.label("&Memory for captured lines (MB):", 7, 9, 130, 9)
        .edit(ID_LIMIT, 140, 7, 73, ES_NUMBER);
    t.label(
        "When the limit is reached the oldest lines are dropped.",
        7,
        28,
        206,
        18,
    );
    t.button("OK", IDOK as u16, 107, 55, 52, true);
    t.button("Cancel", IDCANCEL as u16, 162, 55, 52, false);
    let st = LimitState {
        init: current_mb,
        result: Cell::new(None),
    };
    (t.run(owner, limit_proc, &st) == IDOK as isize)
        .then(|| st.result.get())
        .flatten()
}

unsafe extern "system" fn limit_proc(dlg: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    if let Some(b) = dark::dialog_ctlcolor(msg, wp, lp) {
        return b;
    }
    if msg == WM_INITDIALOG {
        dark::init_dialog(dlg);
        unsafe { SetWindowLongPtrW(dlg, GWLP_USERDATA, lp as _) };
        let st = unsafe { &*(lp as *const LimitState) };
        set_text(dlg, ID_LIMIT, &st.init.to_string());
        return 1;
    }
    let Some(st) = (unsafe { state::<LimitState>(dlg) }) else {
        return 0;
    };
    if msg != WM_COMMAND {
        return 0;
    }
    match loword(wp) as i32 {
        IDOK => match get_text(dlg, ID_LIMIT).trim().parse::<u32>() {
            Ok(mb) if (16..=1 << 20).contains(&mb) => {
                st.result.set(Some(mb));
                unsafe { EndDialog(dlg, IDOK as isize) };
            }
            _ => {
                message_box(
                    dlg,
                    "Enter a size between 16 and 1048576 MB.",
                    MB_OK | MB_ICONWARNING,
                );
                unsafe { SetFocus(GetDlgItem(dlg, ID_LIMIT as i32)) };
            }
        },
        IDCANCEL => unsafe {
            EndDialog(dlg, IDCANCEL as isize);
        },
        _ => return 0,
    }
    1
}
