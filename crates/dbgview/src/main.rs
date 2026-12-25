//! DebugView-rs: native Win32 viewer for OutputDebugString and kernel DbgPrint output.
#![windows_subsystem = "windows"]

mod dark;
mod dialogs;
mod fileio;
mod icons;
mod settings;
mod ui;

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use dbgview_core::capture::{CaptureError, DbwinCapture, Pid, Source};
use dbgview_core::filter::FilterSet;
use dbgview_core::ingest::{Ingest, IngestShared};
use dbgview_core::kdebug::VerboseKernel;
use dbgview_core::kernel::{Backend, KernelCapture};
use dbgview_core::logfile::LogWriter;
use dbgview_core::store::{LineRef, Store, StoreSink};
use dbgview_core::time::{LocalClock, fmt_clock, fmt_elapsed};
use dbgview_core::win::{is_elevated, wide};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateSolidBrush,
    DeleteObject, ETO_CLIPPED, ExtTextOutW, FillRect, GetSysColor, GetTextExtentPoint32W, HBRUSH,
    HDC, HFONT, InvalidateRect, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::Dialogs::{
    CF_FORCEFONTEXIST, CF_INITTOLOGFONTSTRUCT, CF_NOVERTFONTS, CF_SCREENFONTS, CHOOSEFONTW,
    ChooseFontW, FINDMSGSTRINGW, FINDREPLACEW, FR_DIALOGTERM, FR_DOWN, FR_ENABLEHOOK, FR_FINDNEXT,
    FR_MATCHCASE, FR_WHOLEWORD, FindTextW,
};
use windows_sys::Win32::UI::Controls::{
    BTNS_BUTTON, BTNS_CHECK, BTNS_SEP, CCS_NODIVIDER, CCS_TOP, CDDS_ITEMPREPAINT, CDDS_POSTPAINT,
    CDDS_PREPAINT, CDRF_DODEFAULT, CDRF_NOTIFYITEMDRAW, CDRF_NOTIFYPOSTPAINT, CDRF_SKIPDEFAULT,
    HIMAGELIST, ICC_BAR_CLASSES, ICC_LISTVIEW_CLASSES, ILC_COLOR32, INITCOMMONCONTROLSEX,
    ImageList_Create, ImageList_Destroy, InitCommonControlsEx, LVCF_FMT, LVCF_SUBITEM, LVCF_TEXT,
    LVCF_WIDTH, LVCFMT_LEFT, LVCFMT_RIGHT, LVCOLUMNW, LVIF_TEXT, LVIR_BOUNDS, LVIS_FOCUSED,
    LVIS_SELECTED, LVITEMW, LVM_ENSUREVISIBLE, LVM_GETCOLUMNWIDTH, LVM_GETCOUNTPERPAGE,
    LVM_GETHEADER, LVM_GETITEMRECT, LVM_GETITEMSTATE, LVM_GETNEXTITEM, LVM_GETTOPINDEX,
    LVM_INSERTCOLUMNW, LVM_SCROLL, LVM_SETBKCOLOR, LVM_SETCOLUMNWIDTH,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETIMAGELIST, LVM_SETITEMCOUNT, LVM_SETITEMSTATE,
    LVN_GETDISPINFOW, LVN_ODFINDITEMW, LVNI_FOCUSED, LVNI_SELECTED, LVS_EX_DOUBLEBUFFER,
    LVS_EX_FULLROWSELECT, LVS_NOSORTHEADER, LVS_OWNERDATA, LVS_REPORT, LVS_SHOWSELALWAYS,
    LVSICF_NOINVALIDATEALL, LVSICF_NOSCROLL, LVSIL_SMALL, NM_CUSTOMDRAW, NM_KILLFOCUS, NM_SETFOCUS,
    NMCUSTOMDRAW, NMHDR, NMLVCUSTOMDRAW, NMLVDISPINFOW, NMTBCUSTOMDRAW, NMTTDISPINFOW, SB_SETPARTS,
    SB_SETTEXTW, SBARS_SIZEGRIP, STATUSCLASSNAMEW, TB_ADDBUTTONSW, TB_AUTOSIZE,
    TB_BUTTONSTRUCTSIZE, TB_CHECKBUTTON, TB_GETTOOLTIPS, TB_SETEXTENDEDSTYLE, TB_SETIMAGELIST,
    TBBUTTON, TBSTATE_ENABLED, TBSTYLE_EX_DOUBLEBUFFER, TBSTYLE_FLAT, TBSTYLE_TOOLTIPS,
    TOOLBARCLASSNAMEW, TTN_GETDISPINFOW, WC_LISTVIEWW,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, VK_DOWN, VK_END, VK_F3, VK_HOME, VK_NEXT, VK_PRIOR, VK_UP,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{PCWSTR, w};

use crate::dialogs::{FilterEdit, compile, filter_dialog, limit_dialog, rotation_dialog};
use crate::settings::{COLUMNS, CapOption, Failed, Settings};
use crate::ui::{
    APP_NAME, Metrics, brush, create_font, hiword, log_file_dialog, loword, message_box,
    open_file_dialog, pick_face, rect_h, save_file_dialog, scale, set_clipboard_text, thousands,
};

const IDC_LIST: usize = 100;
const IDC_TOOLBAR: usize = 101;
const IDC_STATUS: usize = 102;

const ID_FILE_OPEN: u16 = 1001;
const ID_FILE_SAVE: u16 = 1002;
const ID_FILE_SAVEAS: u16 = 1003;
const ID_FILE_LOG: u16 = 1004;
const ID_FILE_EXIT: u16 = 1005;
const ID_FILE_ROTATION: u16 = 1006;
const ID_EDIT_COPY: u16 = 1101;
const ID_EDIT_SELECTALL: u16 = 1102;
const ID_EDIT_FIND: u16 = 1103;
const ID_EDIT_FINDNEXT: u16 = 1104;
const ID_EDIT_FINDPREV: u16 = 1105;
const ID_EDIT_CLEAR: u16 = 1106;
const ID_EDIT_FILTER: u16 = 1107;
const ID_EDIT_LIMIT: u16 = 1108;
const ID_CAP_EVENTS: u16 = 1201;
const ID_CAP_WIN32: u16 = 1202;
const ID_CAP_GLOBAL: u16 = 1203;
const ID_CAP_KERNEL: u16 = 1204;
const ID_CAP_VERBOSE: u16 = 1205;
const ID_CAP_MERGE: u16 = 1206;
const ID_OPT_ONTOP: u16 = 1301;
const ID_OPT_AUTOSCROLL: u16 = 1302;
const ID_OPT_CLOCK: u16 = 1303;
const ID_OPT_MILLIS: u16 = 1304;
const ID_OPT_FONT: u16 = 1305;
const ID_OPT_ADMIN: u16 = 1306;
const ID_HELP_ABOUT: u16 = 1401;
const ID_HELP_DRIVER: u16 = 1402;
const ID_CTX_INCLUDE: u16 = 1501;
const ID_CTX_EXCLUDE: u16 = 1502;
const ID_CTX_HIGHLIGHT: u16 = 1503;

const TIMER_SYNC: usize = 1;
const TIMER_STATUS: usize = 2;
const SYNC_MS: u32 = 33;
const STATUS_MS: u32 = 500;

const COL_SEQ: usize = 0;
const COL_TIME: usize = 1;
const COL_PID: usize = 2;
const COL_PROC: usize = 3;
const COL_TEXT: usize = 4;
const COLUMN_TITLES: [&str; COLUMNS] = ["#", "Time", "PID", "Process", "Debug Print"];

/// Characters of a message converted per cell at most (wider cells are clipped anyway).
const MAX_DRAW_CHARS: usize = 8192;

/// Toolbar: (command, glyph, check button, tooltip).
const TOOLBAR: &[(u16, u16, bool, PCWSTR)] = &[
    (ID_FILE_OPEN, 0xE838, false, w!("Open log (Ctrl+O)")),
    (ID_FILE_SAVE, 0xE74E, false, w!("Save (Ctrl+S)")),
    (0, 0, false, std::ptr::null()),
    (ID_CAP_EVENTS, 0xE7C8, true, w!("Capture (Ctrl+E)")),
    (ID_OPT_AUTOSCROLL, 0xE74B, true, w!("Autoscroll (Ctrl+A)")),
    (0, 0, false, std::ptr::null()),
    (ID_EDIT_CLEAR, 0xE74D, false, w!("Clear display (Ctrl+X)")),
    (0, 0, false, std::ptr::null()),
    (ID_OPT_CLOCK, 0xE823, true, w!("Clock time (Ctrl+T)")),
    (0, 0, false, std::ptr::null()),
    (
        ID_EDIT_FILTER,
        0xE71C,
        false,
        w!("Filter / Highlight (Ctrl+L)"),
    ),
    (ID_EDIT_FIND, 0xE721, false, w!("Find (Ctrl+F)")),
    (0, 0, false, std::ptr::null()),
    (ID_OPT_ONTOP, 0xE718, true, w!("Always on top")),
];

#[derive(Clone, Copy)]
struct Theme {
    bg: u32,
    fg: u32,
    meta: u32,
    process: u32,
    sel_bg: u32,
    sel_bg_inactive: u32,
    sel_fg: u32,
    stripe_global: u32,
    stripe_kernel: u32,
    stripe_file: u32,
    glyph: u32,
    record: u32,
}

impl Theme {
    fn current() -> Self {
        use settings::rgb;
        let sys = |i| unsafe { GetSysColor(i) };
        if dark::high_contrast() {
            let (bg, fg) = (sys(COLOR_WINDOW), sys(COLOR_WINDOWTEXT));
            Theme {
                bg,
                fg,
                meta: fg,
                process: fg,
                sel_bg: sys(COLOR_HIGHLIGHT),
                sel_bg_inactive: sys(COLOR_HIGHLIGHT),
                sel_fg: sys(COLOR_HIGHLIGHTTEXT),
                stripe_global: fg,
                stripe_kernel: fg,
                stripe_file: bg,
                glyph: fg,
                record: fg,
            }
        } else {
            Theme {
                bg: dark::SURFACE,
                fg: rgb(0xD8, 0xD8, 0xD8),
                meta: rgb(0x80, 0x80, 0x80),
                process: rgb(0x7C, 0xA8, 0xDC),
                sel_bg: rgb(0x26, 0x4F, 0x78),
                sel_bg_inactive: rgb(0x34, 0x34, 0x34),
                sel_fg: rgb(0xFF, 0xFF, 0xFF),
                stripe_global: rgb(0xE0, 0x9B, 0x2D),
                stripe_kernel: rgb(0xA0, 0x7C, 0xF0),
                stripe_file: rgb(0x60, 0x60, 0x60),
                glyph: rgb(0xC8, 0xC8, 0xC8),
                record: rgb(0xF0, 0x50, 0x50),
            }
        }
    }
}

#[derive(Default)]
struct Captures {
    local: Option<DbwinCapture>,
    global: Option<DbwinCapture>,
    kernel: Option<KernelCapture>,
    verbose: Option<VerboseKernel>,
}

struct Find {
    fr: Box<FINDREPLACEW>,
    buf: Box<[u16; 512]>,
    dlg: Cell<HWND>,
    msg: u32,
}

/// All UI state. Lives on the UI thread; interior mutability keeps re-entrant window
/// messages (modal loops, synchronous notifications) sound.
struct App {
    hwnd: Cell<HWND>,
    list: Cell<HWND>,
    toolbar: Cell<HWND>,
    status: Cell<HWND>,
    menu: Cell<HMENU>,
    dpi: Cell<u32>,
    font: Cell<HFONT>,
    ui_font: Cell<HFONT>,
    metrics: Cell<Metrics>,
    row_h: Cell<i32>,
    row_images: Cell<HIMAGELIST>,
    tb_images: Cell<HIMAGELIST>,
    theme: Cell<Theme>,
    clock: Cell<LocalClock>,

    store: Arc<RwLock<Store>>,
    shared: Arc<IngestShared>,
    log: Arc<Mutex<Option<LogWriter>>>,
    ingest: RefCell<Option<Ingest>>,
    caps: RefCell<Captures>,
    /// The user's choices; see [`Failed`] for sources that could not start.
    s: RefCell<Settings>,
    failed: Cell<Failed>,
    /// A log was loaded: capture waits until the user turns it on again.
    paused: Cell<bool>,
    filter: RefCell<Arc<FilterSet>>,

    // Listview ↔ store view synchronization.
    base: Cell<u64>,
    count: Cell<u64>,
    generation: Cell<u64>,
    list_focused: Cell<bool>,

    scratch: RefCell<(String, Vec<u16>)>,
    rate: Cell<(Instant, u64, f64)>,
    status_cache: RefCell<[String; 5]>,
    find: Find,
    save_path: RefCell<Option<PathBuf>>,
    loaded_file: RefCell<Option<String>>,
}

fn send(hwnd: HWND, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe { SendMessageW(hwnd, msg, wp, lp) }
}

impl App {
    fn new(settings: Settings) -> App {
        let store = Arc::new(RwLock::new(Store::new(
            settings.limit_mb as usize * 1024 * 1024,
        )));
        let shared = Arc::new(IngestShared::default());
        shared
            .merge_partial
            .store(settings.merge, Ordering::Relaxed);
        let log = Arc::new(Mutex::new(None));
        let ingest = Ingest::spawn(StoreSink::new(store.clone(), log.clone()), shared.clone());
        let mut fr: Box<FINDREPLACEW> = Box::new(unsafe { std::mem::zeroed() });
        let mut buf = Box::new([0u16; 512]);
        fr.lStructSize = size_of::<FINDREPLACEW>() as u32;
        fr.Flags = FR_DOWN | FR_ENABLEHOOK;
        fr.lpfnHook = Some(dark::dialog_hook);
        fr.lpstrFindWhat = buf.as_mut_ptr();
        fr.wFindWhatLen = buf.len() as u16;
        App {
            hwnd: Cell::new(std::ptr::null_mut()),
            list: Cell::new(std::ptr::null_mut()),
            toolbar: Cell::new(std::ptr::null_mut()),
            status: Cell::new(std::ptr::null_mut()),
            menu: Cell::new(std::ptr::null_mut()),
            dpi: Cell::new(96),
            font: Cell::new(std::ptr::null_mut()),
            ui_font: Cell::new(std::ptr::null_mut()),
            metrics: Cell::new(Metrics::default()),
            row_h: Cell::new(18),
            row_images: Cell::new(0),
            tb_images: Cell::new(0),
            theme: Cell::new(Theme::current()),
            clock: Cell::new(LocalClock::new()),
            store,
            shared,
            log,
            ingest: RefCell::new(Some(ingest)),
            caps: RefCell::new(Captures::default()),
            s: RefCell::new(settings),
            failed: Cell::new(Failed::default()),
            paused: Cell::new(false),
            filter: RefCell::new(Arc::new(FilterSet::default())),
            base: Cell::new(0),
            count: Cell::new(0),
            generation: Cell::new(u64::MAX),
            list_focused: Cell::new(false),
            scratch: RefCell::new((String::new(), Vec::new())),
            rate: Cell::new((Instant::now(), 0, 0.0)),
            status_cache: RefCell::new(Default::default()),
            find: Find {
                fr,
                buf,
                dlg: Cell::new(std::ptr::null_mut()),
                msg: unsafe { RegisterWindowMessageW(FINDMSGSTRINGW) },
            },
            save_path: RefCell::new(None),
            loaded_file: RefCell::new(None),
        }
    }

    fn hinst() -> windows_sys::Win32::Foundation::HINSTANCE {
        unsafe { GetModuleHandleW(std::ptr::null()) }
    }

    // ---- creation & layout ---------------------------------------------------------

    fn on_create(&self, hwnd: HWND) {
        self.dpi.set(unsafe { GetDpiForWindow(hwnd) });
        dark::title_bar(hwnd);
        let hinst = Self::hinst();
        unsafe {
            let tb = CreateWindowExW(
                0,
                TOOLBARCLASSNAMEW,
                std::ptr::null(),
                WS_CHILD
                    | WS_VISIBLE
                    | TBSTYLE_FLAT
                    | TBSTYLE_TOOLTIPS
                    | CCS_TOP as u32
                    | CCS_NODIVIDER as u32,
                0,
                0,
                0,
                0,
                hwnd,
                IDC_TOOLBAR as HMENU,
                hinst,
                std::ptr::null(),
            );
            self.toolbar.set(tb);
            send(tb, TB_BUTTONSTRUCTSIZE, size_of::<TBBUTTON>(), 0);
            send(tb, TB_SETEXTENDEDSTYLE, 0, TBSTYLE_EX_DOUBLEBUFFER as isize);
            self.rebuild_toolbar_images();
            let mut image = 0;
            let buttons: Vec<TBBUTTON> = TOOLBAR
                .iter()
                .map(|&(id, _, check, _)| {
                    let mut b: TBBUTTON = std::mem::zeroed();
                    if id == 0 {
                        b.fsStyle = BTNS_SEP as u8;
                    } else {
                        b.iBitmap = image;
                        image += 1;
                        b.idCommand = id as i32;
                        b.fsState = TBSTATE_ENABLED as u8;
                        b.fsStyle = if check { BTNS_CHECK } else { BTNS_BUTTON } as u8;
                        b.iString = -1;
                    }
                    b
                })
                .collect();
            send(tb, TB_ADDBUTTONSW, buttons.len(), buttons.as_ptr() as isize);
            send(tb, TB_AUTOSIZE, 0, 0);
            dark::set_theme(send(tb, TB_GETTOOLTIPS, 0, 0) as HWND, "DarkMode_Explorer");

            let sb = CreateWindowExW(
                0,
                STATUSCLASSNAMEW,
                std::ptr::null(),
                WS_CHILD | WS_VISIBLE | SBARS_SIZEGRIP,
                0,
                0,
                0,
                0,
                hwnd,
                IDC_STATUS as HMENU,
                hinst,
                std::ptr::null(),
            );
            self.status.set(sb);
            dark::status_bar(sb);

            let list = CreateWindowExW(
                0,
                WC_LISTVIEWW,
                std::ptr::null(),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_CLIPSIBLINGS
                    | WS_TABSTOP
                    | LVS_REPORT
                    | LVS_OWNERDATA
                    | LVS_SHOWSELALWAYS
                    | LVS_NOSORTHEADER,
                0,
                0,
                0,
                0,
                hwnd,
                IDC_LIST as HMENU,
                hinst,
                std::ptr::null(),
            );
            self.list.set(list);
            let ex = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
            send(list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex as isize);
            // Rows paint themselves; this is the area below the last row.
            send(list, LVM_SETBKCOLOR, 0, self.theme.get().bg as isize);
            dark::set_theme(list, "DarkMode_Explorer");
            dark::set_theme(
                send(list, LVM_GETHEADER, 0, 0) as HWND,
                "DarkMode_ItemsView",
            );
            let widths = self.s.borrow().columns;
            for (i, title) in COLUMN_TITLES.iter().enumerate() {
                let t = wide(title);
                let col = LVCOLUMNW {
                    mask: LVCF_FMT | LVCF_WIDTH | LVCF_TEXT | LVCF_SUBITEM,
                    fmt: if i == COL_SEQ || i == COL_PID {
                        LVCFMT_RIGHT
                    } else {
                        LVCFMT_LEFT
                    },
                    cx: scale(widths[i], self.dpi.get()),
                    pszText: t.as_ptr() as *mut u16,
                    iSubItem: i as i32,
                    ..std::mem::zeroed()
                };
                send(
                    list,
                    LVM_INSERTCOLUMNW,
                    i,
                    &col as *const LVCOLUMNW as isize,
                );
            }
            SetWindowSubclass(list, Some(list_subclass), 1, self as *const App as usize);
            self.apply_font();

            let menu = build_menu();
            self.menu.set(menu);
            SetMenu(hwnd, menu);

            SetTimer(hwnd, TIMER_SYNC, SYNC_MS, None);
            SetTimer(hwnd, TIMER_STATUS, STATUS_MS, None);
        }
        self.apply_filter_from_settings();
        if self.s.borrow().on_top {
            self.apply_on_top();
        }
        self.refresh_state();
    }

    fn rebuild_toolbar_images(&self) {
        let th = self.theme.get();
        let glyphs: Vec<(u16, u32)> = TOOLBAR
            .iter()
            .filter(|t| t.0 != 0)
            .map(|&(id, g, _, _)| {
                (
                    g,
                    if id == ID_CAP_EVENTS {
                        th.record
                    } else {
                        th.glyph
                    },
                )
            })
            .collect();
        let himl = icons::imagelist(scale(16, self.dpi.get()), &glyphs);
        send(self.toolbar.get(), TB_SETIMAGELIST, 0, himl);
        let old = self.tb_images.replace(himl);
        if old != 0 {
            unsafe { ImageList_Destroy(old) };
        }
        send(self.toolbar.get(), TB_AUTOSIZE, 0, 0);
    }

    fn apply_font(&self) {
        let (face, pt) = {
            let s = self.s.borrow();
            (s.font_face.clone(), s.font_pt)
        };
        let face = if face.is_empty() {
            pick_face(&["Cascadia Mono", "Consolas"])
        } else {
            face
        };
        let dpi = self.dpi.get();
        let (font, _, m) = create_font(&face, pt, dpi);
        let list = self.list.get();
        send(list, WM_SETFONT, font as usize, 1);
        let old = self.font.replace(font);
        if !old.is_null() {
            unsafe { DeleteObject(old) };
        }
        // Header and status bar use the system UI font, not the log font.
        let ui = ui_font(dpi);
        send(
            send(list, LVM_GETHEADER, 0, 0) as HWND,
            WM_SETFONT,
            ui as usize,
            1,
        );
        send(self.status.get(), WM_SETFONT, ui as usize, 1);
        let old = self.ui_font.replace(ui);
        if !old.is_null() {
            unsafe { DeleteObject(old) };
        }
        self.metrics.set(m);
        // Row height comes from the small image list: a little air around the text.
        let row = m.height + scale(5, dpi);
        self.row_h.set(row);
        let himl = unsafe { ImageList_Create(1, row, ILC_COLOR32, 1, 0) };
        send(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, himl);
        let old = self.row_images.replace(himl);
        if old != 0 {
            unsafe { ImageList_Destroy(old) };
        }
    }

    fn layout(&self) {
        let (tb, sb, list) = (self.toolbar.get(), self.status.get(), self.list.get());
        if list.is_null() {
            return;
        }
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            send(tb, TB_AUTOSIZE, 0, 0);
            send(sb, WM_SIZE, 0, 0);
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(tb, &mut r);
            let tb_h = rect_h(&r);
            GetWindowRect(sb, &mut r);
            let sb_h = rect_h(&r);
            GetClientRect(self.hwnd.get(), &mut rc);
            MoveWindow(list, 0, tb_h, rc.right, (rc.bottom - tb_h - sb_h).max(0), 1);
        }
        let dpi = self.dpi.get();
        let mut parts = [
            scale(230, dpi),
            scale(220, dpi),
            scale(120, dpi),
            scale(150, dpi),
            -1,
        ];
        for i in 1..4 {
            parts[i] += parts[i - 1];
        }
        send(sb, SB_SETPARTS, parts.len(), parts.as_ptr() as isize);
        *self.status_cache.borrow_mut() = Default::default();
        self.update_status();
    }

    fn on_dpi_changed(&self, dpi: u32, suggested: &RECT) {
        let old = self.dpi.replace(dpi);
        let list = self.list.get();
        for c in 0..COLUMNS {
            let w = send(list, LVM_GETCOLUMNWIDTH, c, 0) as i32;
            send(
                list,
                LVM_SETCOLUMNWIDTH,
                c,
                (w as i64 * dpi as i64 / old as i64) as isize,
            );
        }
        self.apply_font();
        self.rebuild_toolbar_images();
        unsafe {
            SetWindowPos(
                self.hwnd.get(),
                std::ptr::null_mut(),
                suggested.left,
                suggested.top,
                suggested.right - suggested.left,
                suggested.bottom - suggested.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        self.layout();
    }

    // ---- store ↔ listview -----------------------------------------------------------

    fn set_item_count(&self, n: u64, flags: u32) {
        send(
            self.list.get(),
            LVM_SETITEMCOUNT,
            n.min(i32::MAX as u64) as usize,
            flags as isize,
        );
    }

    fn select_only(&self, item: Option<usize>) {
        let list = self.list.get();
        let clear = LVITEMW {
            stateMask: LVIS_SELECTED | LVIS_FOCUSED,
            state: 0,
            ..unsafe { std::mem::zeroed() }
        };
        send(
            list,
            LVM_SETITEMSTATE,
            usize::MAX,
            &clear as *const LVITEMW as isize,
        );
        if let Some(i) = item {
            let set = LVITEMW {
                stateMask: LVIS_SELECTED | LVIS_FOCUSED,
                state: LVIS_SELECTED | LVIS_FOCUSED,
                ..unsafe { std::mem::zeroed() }
            };
            send(list, LVM_SETITEMSTATE, i, &set as *const LVITEMW as isize);
        }
    }

    /// Pulls the store's view into the listview (timer, ~30 Hz).
    fn sync(&self) {
        let (start, end, generation) = {
            let st = self.store.read().expect("store");
            let (a, e) = st.view_range();
            (a, e, st.generation())
        };
        let list = self.list.get();
        let autoscroll = self.s.borrow().autoscroll;
        let count = end - start;
        if generation != self.generation.get() {
            self.generation.set(generation);
            self.base.set(start);
            self.count.set(count);
            self.select_only(None);
            self.set_item_count(count, 0);
        } else {
            let shift = start.saturating_sub(self.base.get());
            if shift == 0 && count == self.count.get() {
                return;
            }
            if shift > 0 {
                // Oldest lines were evicted: shift so the user keeps looking at the same lines.
                let top = send(list, LVM_GETTOPINDEX, 0, 0).max(0) as u64;
                let focus = send(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
                self.base.set(start);
                self.count.set(count);
                self.select_only(None);
                self.set_item_count(count, LVSICF_NOSCROLL);
                unsafe { InvalidateRect(list, std::ptr::null(), 0) };
                if !autoscroll {
                    let up = shift.min(top) as i64 * self.row_h.get() as i64;
                    send(list, LVM_SCROLL, 0, -(up.min(i32::MAX as i64)) as isize);
                    if focus >= 0 && focus as u64 >= shift {
                        self.select_only(Some((focus as u64 - shift) as usize));
                    }
                }
            } else {
                self.count.set(count);
                self.set_item_count(count, LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL);
            }
        }
        if autoscroll && count > 0 {
            send(list, LVM_ENSUREVISIBLE, (count - 1) as usize, 0);
        }
    }

    /// Autoscroll follows the user: scrolling away from the end pauses it, scrolling back
    /// to the end resumes it.
    fn after_user_scroll(&self) {
        let count = self.count.get();
        if count == 0 {
            return;
        }
        let list = self.list.get();
        let top = send(list, LVM_GETTOPINDEX, 0, 0).max(0) as u64;
        let per = send(list, LVM_GETCOUNTPERPAGE, 0, 0).max(1) as u64;
        let at_end = top + per >= count;
        let changed = {
            let mut s = self.s.borrow_mut();
            let changed = s.autoscroll != at_end;
            s.autoscroll = at_end;
            changed
        };
        if changed {
            self.refresh_state();
        }
    }

    fn line_at<'a>(&self, store: &'a Store, item: usize) -> Option<LineRef<'a>> {
        store.view_line(self.base.get() + item as u64)
    }

    fn format_cell(
        &self,
        out: &mut String,
        col: usize,
        l: &LineRef,
        epoch: u64,
        clock: bool,
        millis: bool,
    ) {
        use std::fmt::Write;
        match col {
            COL_SEQ => {
                let _ = write!(out, "{}", l.seq);
            }
            COL_TIME if clock => fmt_clock(out, self.clock.get().to_local(l.time), millis),
            COL_TIME => fmt_elapsed(out, l.time, epoch),
            COL_PID => {
                let _ = write!(out, "{}", Pid(l.pid));
            }
            COL_PROC => out.push_str(l.process),
            _ => out.push_str(l.text),
        }
    }

    // ---- painting ---------------------------------------------------------------------

    fn draw_row(&self, hdc: HDC, item: usize) {
        let list = self.list.get();
        let mut rc = RECT {
            left: LVIR_BOUNDS as i32,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if send(list, LVM_GETITEMRECT, item, &mut rc as *mut RECT as isize) == 0 {
            return;
        }
        let state = send(
            list,
            LVM_GETITEMSTATE,
            item,
            (LVIS_SELECTED | LVIS_FOCUSED) as isize,
        ) as u32;
        let selected = state & LVIS_SELECTED != 0;
        // Ask the listview everything before taking the store lock: no window
        // messages are sent while it is held.
        let widths: [i32; COLUMNS] =
            std::array::from_fn(|c| send(list, LVM_GETCOLUMNWIDTH, c, 0) as i32);
        let th = self.theme.get();
        let store = self.store.read().expect("store");
        let Some(line) = self.line_at(&store, item) else {
            unsafe { FillRect(hdc, &rc, brush(th.bg)) };
            return;
        };
        let filter = self.filter.borrow().clone();
        let hl = filter.highlight(line.process, line.text);
        let bg = if selected {
            if self.list_focused.get() {
                th.sel_bg
            } else {
                th.sel_bg_inactive
            }
        } else {
            hl.map_or(th.bg, |c| c.bg)
        };
        unsafe { FillRect(hdc, &rc, brush(bg)) };
        let stripe = match line.src {
            Source::Global => Some(th.stripe_global),
            Source::Kernel => Some(th.stripe_kernel),
            Source::File => Some(th.stripe_file),
            Source::Local => None,
        };
        let dpi = self.dpi.get();
        if let Some(c) = stripe {
            let s = RECT {
                left: rc.left,
                top: rc.top,
                right: rc.left + scale(3, dpi),
                bottom: rc.bottom,
            };
            unsafe { FillRect(hdc, &s, brush(c)) };
        }

        let (clock, millis) = {
            let s = self.s.borrow();
            (s.clock, s.millis)
        };
        let epoch = store.epoch().unwrap_or(line.time);
        let m = self.metrics.get();
        let pad = scale(6, dpi);
        let y = rc.top + (rect_h(&rc) - m.height) / 2;
        let mut scratch = self.scratch.borrow_mut();
        let (text, wbuf) = &mut *scratch;
        unsafe {
            SetBkMode(hdc, TRANSPARENT as i32);
            SelectObject(hdc, self.font.get());
        }
        let mut x = rc.left;
        for (col, &w) in widths.iter().enumerate() {
            let cell = RECT {
                left: x + pad,
                top: rc.top,
                right: x + w - pad,
                bottom: rc.bottom,
            };
            x += w;
            if cell.right <= cell.left {
                continue;
            }
            text.clear();
            self.format_cell(text, col, &line, epoch, clock, millis);
            wbuf.clear();
            if col == COL_TEXT {
                let max = ((cell.right - cell.left) / (m.ave_width / 2).max(1)) as usize + 8;
                expand_for_display(text, wbuf, max.min(MAX_DRAW_CHARS));
            } else {
                wbuf.extend(text.encode_utf16());
            }
            let color = if selected {
                th.sel_fg
            } else if let Some(c) = hl {
                c.fg
            } else {
                match col {
                    COL_TEXT => th.fg,
                    COL_PROC => th.process,
                    _ => th.meta,
                }
            };
            let mut tx = cell.left;
            if col == COL_SEQ || col == COL_PID {
                let mut size = windows_sys::Win32::Foundation::SIZE { cx: 0, cy: 0 };
                unsafe { GetTextExtentPoint32W(hdc, wbuf.as_ptr(), wbuf.len() as i32, &mut size) };
                tx = (cell.right - size.cx).max(cell.left);
            }
            unsafe {
                SetTextColor(hdc, color);
                ExtTextOutW(
                    hdc,
                    tx,
                    y,
                    ETO_CLIPPED,
                    &cell,
                    wbuf.as_ptr(),
                    wbuf.len() as u32,
                    std::ptr::null(),
                );
            }
        }
    }

    fn on_custom_draw(&self, cd: &NMLVCUSTOMDRAW) -> LRESULT {
        match cd.nmcd.dwDrawStage {
            CDDS_PREPAINT => (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as LRESULT,
            CDDS_ITEMPREPAINT => {
                self.draw_row(cd.nmcd.hdc, cd.nmcd.dwItemSpec);
                CDRF_SKIPDEFAULT as LRESULT
            }
            CDDS_POSTPAINT => {
                self.paint_below_rows(cd.nmcd.hdc);
                CDRF_DODEFAULT as LRESULT
            }
            _ => CDRF_DODEFAULT as LRESULT,
        }
    }

    /// The listview draws column divider lines below the last row; paint them over.
    fn paint_below_rows(&self, hdc: HDC) {
        let list = self.list.get();
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe { GetClientRect(list, &mut rc) };
        let top = send(list, LVM_GETTOPINDEX, 0, 0).max(0) as u64;
        let per_page = send(list, LVM_GETCOUNTPERPAGE, 0, 0).max(0) as u64;
        let count = self.count.get();
        rc.top = if count > top {
            let last = (top + per_page).min(count - 1) as usize;
            let mut item = RECT {
                left: LVIR_BOUNDS as i32,
                top: 0,
                right: 0,
                bottom: 0,
            };
            send(list, LVM_GETITEMRECT, last, &mut item as *mut RECT as isize);
            item.bottom
        } else {
            let mut hr: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetWindowRect(send(list, LVM_GETHEADER, 0, 0) as HWND, &mut hr) };
            rect_h(&hr)
        };
        if rc.top < rc.bottom {
            unsafe { FillRect(hdc, &rc, brush(self.theme.get().bg)) };
        }
    }

    /// Text for accessibility and tooltips (painting does not use it).
    fn on_get_dispinfo(&self, di: &mut NMLVDISPINFOW) {
        if di.item.mask & LVIF_TEXT == 0 || di.item.pszText.is_null() || di.item.cchTextMax <= 0 {
            return;
        }
        let store = self.store.read().expect("store");
        let mut text = String::new();
        if let Some(l) = self.line_at(&store, di.item.iItem as usize) {
            let s = self.s.borrow();
            let epoch = store.epoch().unwrap_or(l.time);
            self.format_cell(
                &mut text,
                di.item.iSubItem as usize,
                &l,
                epoch,
                s.clock,
                s.millis,
            );
        }
        let max = di.item.cchTextMax as usize - 1;
        let mut n = 0;
        for (i, u) in text.encode_utf16().take(max).enumerate() {
            unsafe { *di.item.pszText.add(i) = u };
            n = i + 1;
        }
        unsafe { *di.item.pszText.add(n) = 0 };
    }

    fn on_notify(&self, hdr: *const NMHDR) -> LRESULT {
        let h = unsafe { &*hdr };
        if h.hwndFrom == self.list.get() {
            match h.code {
                NM_CUSTOMDRAW => {
                    return self.on_custom_draw(unsafe { &*(hdr as *const NMLVCUSTOMDRAW) });
                }
                LVN_GETDISPINFOW => {
                    self.on_get_dispinfo(unsafe { &mut *(hdr as *mut NMLVDISPINFOW) })
                }
                LVN_ODFINDITEMW => return -1,
                NM_SETFOCUS | NM_KILLFOCUS => {
                    self.list_focused.set(h.code == NM_SETFOCUS);
                    unsafe { InvalidateRect(self.list.get(), std::ptr::null(), 0) };
                }
                _ => {}
            }
        } else if h.hwndFrom == self.toolbar.get() && h.code == NM_CUSTOMDRAW && dark::enabled() {
            return dark::toolbar_custom_draw(
                unsafe { &*(hdr as *const NMTBCUSTOMDRAW) },
                self.tb_images.get(),
                scale(4, self.dpi.get()),
            );
        } else if h.code == TTN_GETDISPINFOW {
            let di = unsafe { &mut *(hdr as *mut NMTTDISPINFOW) };
            if let Some(t) = TOOLBAR
                .iter()
                .find(|t| t.0 as usize == h.idFrom && t.0 != 0)
            {
                di.lpszText = t.3 as *mut u16;
            }
        }
        0
    }

    // ---- state display ----------------------------------------------------------------

    fn refresh_state(&self) {
        let s = self.s.borrow().clone();
        let menu = self.menu.get();
        let logging = self.log.lock().expect("log").is_some();
        let check = |id: u16, on: bool| unsafe {
            CheckMenuItem(
                menu,
                id as u32,
                MF_BYCOMMAND | if on { MF_CHECKED } else { MF_UNCHECKED },
            );
        };
        let capturing = self.capturing();
        let failed = self.failed.get();
        check(ID_CAP_EVENTS, capturing);
        check(ID_CAP_WIN32, s.enabled(CapOption::Local, failed));
        check(ID_CAP_GLOBAL, s.enabled(CapOption::Global, failed));
        check(ID_CAP_KERNEL, s.enabled(CapOption::Kernel, failed));
        check(ID_CAP_VERBOSE, s.enabled(CapOption::Verbose, failed));
        check(ID_CAP_MERGE, s.merge);
        check(ID_OPT_ONTOP, s.on_top);
        check(ID_OPT_AUTOSCROLL, s.autoscroll);
        check(ID_OPT_CLOCK, s.clock);
        check(ID_OPT_MILLIS, s.millis);
        check(ID_FILE_LOG, logging);
        let tb = self.toolbar.get();
        for (id, on) in [
            (ID_CAP_EVENTS, capturing),
            (ID_OPT_AUTOSCROLL, s.autoscroll),
            (ID_OPT_CLOCK, s.clock),
            (ID_OPT_ONTOP, s.on_top),
        ] {
            send(tb, TB_CHECKBUTTON, id as usize, on as isize);
        }
        let host = std::env::var("COMPUTERNAME").unwrap_or_default();
        let mut title = match &*self.loaded_file.borrow() {
            Some(f) => format!("{APP_NAME} - {f}"),
            None => format!("{APP_NAME} on \\\\{host} (local)"),
        };
        if is_elevated() {
            title.push_str(" [Administrator]");
        }
        let t = wide(&title);
        unsafe { SetWindowTextW(self.hwnd.get(), t.as_ptr()) };
        self.update_status();
        unsafe { InvalidateRect(self.list.get(), std::ptr::null(), 0) };
    }

    fn update_status(&self) {
        let sb = self.status.get();
        if sb.is_null() {
            return;
        }
        let caps = self.caps.borrow();
        let mut active = Vec::new();
        if caps.local.is_some() {
            active.push("Win32");
        }
        if caps.global.is_some() {
            active.push("Global");
        }
        if let Some(k) = &caps.kernel {
            active.push(match (k.backend(), caps.verbose.is_some()) {
                (Backend::Driver, false) => "Kernel (driver)",
                (Backend::Driver, true) => "Kernel (driver, verbose)",
                (Backend::Etw, false) => "Kernel (ETW)",
                (Backend::Etw, true) => "Kernel (ETW, verbose)",
            });
        }
        let cap = if active.is_empty() {
            "Capture off".to_owned()
        } else {
            format!("Capturing: {}", active.join(", "))
        };
        drop(caps);

        let (total, shown, mem, limit) = {
            let st = self.store.read().expect("store");
            let (a, e) = st.view_range();
            (st.total() as u64, e - a, st.mem_bytes(), st.limit())
        };
        let lines = if shown == total {
            format!("{} lines", thousands(total))
        } else {
            format!("{} of {} lines", thousands(shown), thousands(total))
        };

        let (t0, m0, mut rate) = self.rate.get();
        let msgs = self.shared.messages.load(Ordering::Relaxed);
        let dt = t0.elapsed().as_secs_f64();
        if dt >= 0.45 {
            rate = (msgs - m0) as f64 / dt;
            self.rate.set((Instant::now(), msgs, rate));
        }
        let rate = format!("{} msg/s", thousands(rate.round() as u64));
        let mem = format!(
            "Memory {} / {} MB",
            mem / (1024 * 1024),
            limit / (1024 * 1024)
        );
        let log = match &*self.log.lock().expect("log") {
            Some(w) => match &w.error {
                Some(e) => format!("Log error: {e}"),
                None => format!("Logging to {}", w.path().display()),
            },
            None => String::new(),
        };
        let mut cache = self.status_cache.borrow_mut();
        for (i, text) in [cap, lines, rate, mem, log].into_iter().enumerate() {
            if cache[i] != text {
                let t = wide(&text);
                send(sb, SB_SETTEXTW, i, t.as_ptr() as isize);
                cache[i] = text;
            }
        }
    }

    // ---- capture ----------------------------------------------------------------------

    /// Capture is on and not paused by a loaded log.
    fn capturing(&self) -> bool {
        self.s.borrow().capture && !self.paused.get()
    }

    /// Starts/stops sources to match the settings. Returns the errors and the options that
    /// only lack administrator rights. Failures go to `failed`, never to the settings.
    fn update_captures(&self) -> (Vec<String>, Vec<CapOption>) {
        let mut errors = Vec::new();
        let mut denied = Vec::new();
        let tx = match &*self.ingest.borrow() {
            Some(i) => i.sender(),
            None => return (errors, denied),
        };
        let on = self.capturing();
        let s = self.s.borrow();
        let c = &mut *self.caps.borrow_mut();
        let mut failed = self.failed.get();
        let mut fail = |failed: &mut Failed, o: CapOption, what: &str, e: CaptureError| {
            failed.insert(o);
            if e == CaptureError::AccessDenied && !is_elevated() {
                denied.push(o);
            }
            errors.push(format!("{what}: {e}"));
        };
        for (slot, o, src, what) in [
            (
                &mut c.local,
                CapOption::Local,
                Source::Local,
                "Capture Win32",
            ),
            (
                &mut c.global,
                CapOption::Global,
                Source::Global,
                "Capture Global Win32",
            ),
        ] {
            if !(on && s.enabled(o, failed)) {
                *slot = None;
            } else if slot.is_none() {
                match DbwinCapture::start(src, tx.clone()) {
                    Ok(cap) => *slot = Some(cap),
                    Err(e) => fail(&mut failed, o, what, e),
                }
            }
        }
        if !(on && s.enabled(CapOption::Kernel, failed)) {
            c.verbose = None;
            c.kernel = None;
        } else if c.kernel.is_none() {
            match KernelCapture::start(tx, self.shared.clone()) {
                Ok(k) => {
                    // Not installed is the normal ETW case; anything else is news.
                    if let Some(e) = k.driver_error()
                        && *e != CaptureError::DriverMissing
                    {
                        errors.push(format!(
                            "Capture Kernel: using ETW because the DebugView driver \
                             is unavailable: {e}."
                        ));
                    }
                    c.kernel = Some(k);
                }
                Err(e) => fail(&mut failed, CapOption::Kernel, "Capture Kernel", e),
            }
        }
        if !(on && s.enabled(CapOption::Verbose, failed)) {
            c.verbose = None;
        } else if c.verbose.is_none() {
            match VerboseKernel::enable() {
                Ok(v) => c.verbose = Some(v),
                Err(e) => {
                    failed.insert(CapOption::Verbose);
                    errors.push(format!("Verbose kernel output: {e}"));
                }
            }
        }
        self.failed.set(failed);
        (errors, denied)
    }

    /// Makes the running sources match the settings; reports failures.
    fn apply_capture(&self) {
        let (errors, denied) = self.update_captures();
        self.refresh_state();
        if errors.is_empty() {
            return;
        }
        let mut text = errors.join("\n\n");
        if denied.is_empty() {
            message_box(self.hwnd.get(), &text, MB_OK | MB_ICONWARNING);
            return;
        }
        text.push_str("\n\nRestart as administrator?");
        if message_box(self.hwnd.get(), &text, MB_YESNO | MB_ICONWARNING) == IDYES {
            let wanted = self.s.borrow().clone();
            self.relaunch_elevated(&wanted);
        } else {
            // Declined: forget the choice rather than ask again at every start.
            let mut s = self.s.borrow_mut();
            for o in denied {
                s.set(o, false);
            }
        }
    }

    /// Flips a capture option, relaunching elevated when it needs that.
    fn toggle_capture(&self, o: CapOption) {
        let mut s = self.s.borrow().clone();
        let on = !s.enabled(o, self.failed.get());
        s.set(o, on);
        s.capture |= on;
        let needs_admin = match o {
            CapOption::Local => None,
            CapOption::Global => Some("Capturing session 0 (services)"),
            CapOption::Kernel => Some("Kernel capture"),
            CapOption::Verbose => Some("Verbose kernel output"),
        };
        if on
            && !is_elevated()
            && let Some(what) = needs_admin
        {
            let text = format!(
                "{what} requires administrator rights.\n\nRestart {APP_NAME} as administrator?"
            );
            if message_box(self.hwnd.get(), &text, MB_YESNO | MB_ICONQUESTION) == IDYES {
                self.relaunch_elevated(&s);
            }
            return;
        }
        *self.s.borrow_mut() = s;
        if on {
            let mut failed = self.failed.get();
            failed.retry(o);
            self.failed.set(failed);
            self.paused.set(false);
        }
        self.apply_capture();
    }

    /// Starts an elevated instance with the settings `wanted` and closes this one. When the
    /// user refuses the elevation, this one carries on as it was.
    fn relaunch_elevated(&self, wanted: &Settings) {
        self.save_settings(wanted);
        // Release the DBWIN objects so the elevated instance can create them.
        *self.caps.borrow_mut() = Captures::default();
        let exe = std::env::current_exe()
            .map(|p| wide(&p.to_string_lossy()))
            .unwrap_or_default();
        // The elevated process starts in another directory.
        let log = self
            .log
            .lock()
            .expect("log")
            .as_ref()
            .map(|w| std::path::absolute(w.path()).unwrap_or_else(|_| w.path().to_owned()));
        let args = wide(&relaunch_args(wanted, log.as_deref()));
        let r = unsafe {
            ShellExecuteW(
                self.hwnd.get(),
                w!("runas"),
                exe.as_ptr(),
                args.as_ptr(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if r as isize > 32 {
            self.shutdown();
            unsafe { DestroyWindow(self.hwnd.get()) };
        } else {
            self.apply_capture();
        }
    }

    // ---- filters ----------------------------------------------------------------------

    fn filter_edit(&self) -> FilterEdit {
        let s = self.s.borrow();
        FilterEdit {
            include: s.include.clone(),
            exclude: s.exclude.clone(),
            highlights: s.highlights.clone(),
        }
    }

    fn apply_filter_from_settings(&self) {
        let set = match compile(&self.filter_edit()) {
            Ok(f) => Arc::new(f),
            Err(_) => Arc::new(FilterSet::default()),
        };
        *self.filter.borrow_mut() = set.clone();
        let busy = unsafe { SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_WAIT)) };
        self.store.write().expect("store").set_filter(set);
        unsafe { SetCursor(busy) };
        self.sync();
        self.update_status();
        unsafe { InvalidateRect(self.list.get(), std::ptr::null(), 0) };
    }

    fn edit_filter(&self) {
        let init = self.filter_edit();
        if let Some(e) = filter_dialog(self.hwnd.get(), &init) {
            {
                let mut s = self.s.borrow_mut();
                s.include = e.include;
                s.exclude = e.exclude;
                s.highlights = e.highlights;
            }
            self.apply_filter_from_settings();
        }
    }

    fn focused_process(&self) -> Option<String> {
        let item = send(
            self.list.get(),
            LVM_GETNEXTITEM,
            usize::MAX,
            LVNI_FOCUSED as isize,
        );
        if item < 0 {
            return None;
        }
        let store = self.store.read().expect("store");
        self.line_at(&store, item as usize)
            .map(|l| l.process.to_owned())
            .filter(|p| !p.is_empty())
    }

    fn quick_filter(&self, id: u16) {
        let Some(process) = self.focused_process() else {
            return;
        };
        {
            let mut s = self.s.borrow_mut();
            let add = |field: &mut String| {
                if field.trim().is_empty() {
                    *field = process.clone();
                } else {
                    field.push_str("; ");
                    field.push_str(&process);
                }
            };
            match id {
                ID_CTX_INCLUDE => add(&mut s.include),
                ID_CTX_EXCLUDE => add(&mut s.exclude),
                _ => {
                    if let Some(h) = s.highlights.iter_mut().find(|h| h.0.trim().is_empty()) {
                        h.0 = process.clone();
                    } else {
                        add(&mut s.highlights[0].0);
                    }
                }
            }
        }
        self.apply_filter_from_settings();
    }

    // ---- commands ---------------------------------------------------------------------

    fn copy_selection(&self) {
        let list = self.list.get();
        let mut selected = Vec::new();
        let mut i = send(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
        while i >= 0 {
            selected.push(i as usize);
            i = send(list, LVM_GETNEXTITEM, i as usize, LVNI_SELECTED as isize);
        }
        let store = self.store.read().expect("store");
        let s = self.s.borrow();
        let mut out = String::new();
        let mut cell = String::new();
        for i in selected {
            if let Some(l) = self.line_at(&store, i) {
                let epoch = store.epoch().unwrap_or(l.time);
                for col in 0..COLUMNS {
                    cell.clear();
                    self.format_cell(&mut cell, col, &l, epoch, s.clock, s.millis);
                    out.push_str(&cell);
                    out.push(if col + 1 == COLUMNS { '\r' } else { '\t' });
                }
                out.push('\n');
            }
        }
        drop((store, s));
        if !out.is_empty() {
            set_clipboard_text(self.hwnd.get(), &out);
        }
    }

    fn clear(&self) {
        self.store.write().expect("store").clear();
        *self.loaded_file.borrow_mut() = None;
        self.sync();
        self.refresh_state();
    }

    fn save(&self, ask: bool) {
        let path = if ask || self.save_path.borrow().is_none() {
            let current = self
                .save_path
                .borrow()
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned());
            match save_file_dialog(self.hwnd.get(), current.as_deref()) {
                Some(p) => p,
                None => return,
            }
        } else {
            self.save_path.borrow().clone().expect("path")
        };
        let busy = unsafe { SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_WAIT)) };
        let r = fileio::save_view(&path, &self.store.read().expect("store"), &self.clock.get());
        unsafe { SetCursor(busy) };
        match r {
            Ok(_) => *self.save_path.borrow_mut() = Some(path),
            Err(e) => {
                message_box(
                    self.hwnd.get(),
                    &format!("Cannot save {}:\n{e}", path.display()),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
    }

    fn open(&self) {
        if let Some(path) = open_file_dialog(self.hwnd.get()) {
            self.load(&path);
        }
    }

    /// Replaces the display with a log file.
    fn load(&self, path: &Path) {
        // Pause capture so that lines do not mix.
        let was_paused = self.paused.replace(true);
        self.apply_capture();
        let busy = unsafe { SetCursor(LoadCursorW(std::ptr::null_mut(), IDC_WAIT)) };
        let r = fileio::load_into(
            path,
            &mut self.store.write().expect("store"),
            &self.clock.get(),
        );
        unsafe { SetCursor(busy) };
        match r {
            Ok(_) => {
                *self.loaded_file.borrow_mut() =
                    path.file_name().map(|f| f.to_string_lossy().into_owned());
                // The last saved file holds other lines: Save must ask before replacing it.
                *self.save_path.borrow_mut() = None;
                self.s.borrow_mut().autoscroll = false;
            }
            Err(e) => {
                message_box(
                    self.hwnd.get(),
                    &format!("Cannot open {}:\n{e}", path.display()),
                    MB_OK | MB_ICONERROR,
                );
                self.paused.set(was_paused);
                self.apply_capture();
            }
        }
        self.sync();
        self.refresh_state();
    }

    fn toggle_log(&self) {
        if self.log.lock().expect("log").take().is_some() {
            self.refresh_state();
            return;
        }
        let Some(path) = log_file_dialog(self.hwnd.get()) else {
            return;
        };
        self.start_log(&path);
        self.refresh_state();
    }

    fn start_log(&self, path: &Path) {
        let (rotate, keep) = self.rotation();
        match LogWriter::open(path, true, rotate, keep) {
            Ok(w) => *self.log.lock().expect("log") = Some(w),
            Err(e) => {
                message_box(
                    self.hwnd.get(),
                    &format!("Cannot open {}:\n{e}", path.display()),
                    MB_OK | MB_ICONERROR,
                );
            }
        }
    }

    /// Log rotation as [`LogWriter`] takes it: size in bytes and files to keep.
    fn rotation(&self) -> (u64, u32) {
        let s = self.s.borrow();
        (s.log_rotate_mb as u64 * 1024 * 1024, s.log_keep)
    }

    fn edit_rotation(&self) {
        let current = {
            let s = self.s.borrow();
            (s.log_rotate_mb, s.log_keep)
        };
        let Some((mb, keep)) = rotation_dialog(self.hwnd.get(), current) else {
            return;
        };
        {
            let mut s = self.s.borrow_mut();
            s.log_rotate_mb = mb;
            s.log_keep = keep;
        }
        let (rotate, keep) = self.rotation();
        if let Some(w) = self.log.lock().expect("log").as_mut() {
            w.set_rotation(rotate, keep);
        }
    }

    fn choose_font(&self) {
        let dpi = self.dpi.get();
        let mut lf: windows_sys::Win32::Graphics::Gdi::LOGFONTW = unsafe { std::mem::zeroed() };
        {
            let s = self.s.borrow();
            let face = if s.font_face.is_empty() {
                pick_face(&["Cascadia Mono", "Consolas"])
            } else {
                s.font_face.clone()
            };
            for (d, c) in lf.lfFaceName.iter_mut().zip(face.encode_utf16().take(31)) {
                *d = c;
            }
            lf.lfHeight = -(s.font_pt * dpi as i32 / 72);
        }
        let mut cf: CHOOSEFONTW = unsafe { std::mem::zeroed() };
        cf.lStructSize = size_of::<CHOOSEFONTW>() as u32;
        cf.hwndOwner = self.hwnd.get();
        cf.lpLogFont = &mut lf;
        cf.Flags = CF_SCREENFONTS | CF_INITTOLOGFONTSTRUCT | CF_NOVERTFONTS | CF_FORCEFONTEXIST;
        if unsafe { ChooseFontW(&mut cf) } != 0 {
            {
                let mut s = self.s.borrow_mut();
                s.font_face = dbgview_core::win::from_wide(&lf.lfFaceName);
                s.font_pt = (cf.iPointSize / 10).clamp(6, 48);
            }
            self.apply_font();
            unsafe { InvalidateRect(self.list.get(), std::ptr::null(), 1) };
        }
    }

    fn apply_on_top(&self) {
        let top = if self.s.borrow().on_top {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        unsafe {
            SetWindowPos(
                self.hwnd.get(),
                top,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
    }

    fn show_find(&self) {
        let dlg = self.find.dlg.get();
        if !dlg.is_null() {
            unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus(dlg) };
            return;
        }
        let fr = &*self.find.fr as *const FINDREPLACEW as *mut FINDREPLACEW;
        unsafe {
            (*fr).hwndOwner = self.hwnd.get();
            self.find.dlg.set(FindTextW(fr));
        }
    }

    fn find_next(&self, down: bool) {
        let needle = dbgview_core::win::from_wide(&self.find.buf[..]);
        if needle.is_empty() {
            self.show_find();
            return;
        }
        let flags = self.find.fr.Flags;
        let mut pat = regex::escape(&needle);
        if flags & FR_WHOLEWORD != 0 {
            pat = format!(r"\b{pat}\b");
        }
        if flags & FR_MATCHCASE == 0 {
            pat = format!("(?i){pat}");
        }
        let Ok(re) = regex::Regex::new(&pat) else {
            return;
        };
        let list = self.list.get();
        let count = self.count.get() as i64;
        let focus = send(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize) as i64;
        let found = {
            let store = self.store.read().expect("store");
            let mut i = if focus < 0 {
                if down { -1 } else { count }
            } else {
                focus
            };
            loop {
                i += if down { 1 } else { -1 };
                if i < 0 || i >= count {
                    break None;
                }
                if let Some(l) = self.line_at(&store, i as usize)
                    && (re.is_match(l.text) || re.is_match(l.process))
                {
                    break Some(i as usize);
                }
            }
        };
        match found {
            Some(i) => {
                if self.s.borrow().autoscroll {
                    self.s.borrow_mut().autoscroll = false;
                    self.refresh_state();
                }
                self.select_only(Some(i));
                send(list, LVM_ENSUREVISIBLE, i, 0);
            }
            None => {
                let owner = if self.find.dlg.get().is_null() {
                    self.hwnd.get()
                } else {
                    self.find.dlg.get()
                };
                message_box(
                    owner,
                    &format!("Cannot find \"{needle}\"."),
                    MB_OK | MB_ICONINFORMATION,
                );
            }
        }
    }

    fn on_find_msg(&self, fr: *const FINDREPLACEW) {
        let flags = unsafe { (*fr).Flags };
        if flags & FR_DIALOGTERM != 0 {
            self.find.dlg.set(std::ptr::null_mut());
        } else if flags & FR_FINDNEXT != 0 {
            self.find_next(flags & FR_DOWN != 0);
        }
    }

    fn context_menu(&self, mut x: i32, mut y: i32) {
        let list = self.list.get();
        if x == -1 && y == -1 {
            let item = send(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize).max(0);
            let mut rc = RECT {
                left: LVIR_BOUNDS as i32,
                top: 0,
                right: 0,
                bottom: 0,
            };
            send(
                list,
                LVM_GETITEMRECT,
                item as usize,
                &mut rc as *mut RECT as isize,
            );
            let mut pt = POINT {
                x: rc.left + 20,
                y: rc.bottom,
            };
            unsafe { windows_sys::Win32::Graphics::Gdi::ClientToScreen(list, &mut pt) };
            (x, y) = (pt.x, pt.y);
        }
        let process = self.focused_process();
        unsafe {
            let m = CreatePopupMenu();
            add_item(m, ID_EDIT_COPY, "&Copy\tCtrl+C");
            AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
            if let Some(p) = &process {
                add_item(m, ID_CTX_INCLUDE, &format!("&Include \"{p}\""));
                add_item(m, ID_CTX_EXCLUDE, &format!("E&xclude \"{p}\""));
                add_item(m, ID_CTX_HIGHLIGHT, &format!("&Highlight \"{p}\""));
                AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
            }
            add_item(m, ID_EDIT_FILTER, "&Filter / Highlight...\tCtrl+L");
            add_item(m, ID_EDIT_CLEAR, "C&lear Display\tCtrl+X");
            TrackPopupMenu(
                m,
                TPM_RIGHTBUTTON,
                x,
                y,
                0,
                self.hwnd.get(),
                std::ptr::null(),
            );
            DestroyMenu(m);
        }
    }

    fn on_command(&self, id: u16) {
        match id {
            ID_FILE_OPEN => self.open(),
            ID_FILE_SAVE => self.save(false),
            ID_FILE_SAVEAS => self.save(true),
            ID_FILE_LOG => self.toggle_log(),
            ID_FILE_ROTATION => self.edit_rotation(),
            ID_FILE_EXIT => unsafe {
                PostMessageW(self.hwnd.get(), WM_CLOSE, 0, 0);
            },
            ID_EDIT_COPY => self.copy_selection(),
            ID_EDIT_SELECTALL => {
                let all = LVITEMW {
                    stateMask: LVIS_SELECTED,
                    state: LVIS_SELECTED,
                    ..unsafe { std::mem::zeroed() }
                };
                send(
                    self.list.get(),
                    LVM_SETITEMSTATE,
                    usize::MAX,
                    &all as *const LVITEMW as isize,
                );
            }
            ID_EDIT_FIND => self.show_find(),
            ID_EDIT_FINDNEXT => self.find_next(true),
            ID_EDIT_FINDPREV => self.find_next(false),
            ID_EDIT_CLEAR => self.clear(),
            ID_EDIT_FILTER => self.edit_filter(),
            ID_EDIT_LIMIT => {
                let current = self.s.borrow().limit_mb;
                if let Some(mb) = limit_dialog(self.hwnd.get(), current) {
                    self.s.borrow_mut().limit_mb = mb;
                    self.store
                        .write()
                        .expect("store")
                        .set_limit(mb as usize * 1024 * 1024);
                    self.sync();
                    self.update_status();
                }
            }
            ID_CAP_EVENTS => {
                let on = !self.capturing();
                self.s.borrow_mut().capture = on;
                self.paused.set(false);
                if on {
                    self.failed.set(Failed::default());
                    *self.loaded_file.borrow_mut() = None;
                }
                self.apply_capture();
            }
            ID_CAP_WIN32 => self.toggle_capture(CapOption::Local),
            ID_CAP_GLOBAL => self.toggle_capture(CapOption::Global),
            ID_CAP_KERNEL => self.toggle_capture(CapOption::Kernel),
            ID_CAP_VERBOSE => self.toggle_capture(CapOption::Verbose),
            ID_CAP_MERGE => {
                let on = {
                    let mut s = self.s.borrow_mut();
                    s.merge = !s.merge;
                    s.merge
                };
                self.shared.merge_partial.store(on, Ordering::Relaxed);
                self.refresh_state();
            }
            ID_OPT_ONTOP => {
                {
                    let mut s = self.s.borrow_mut();
                    s.on_top = !s.on_top;
                }
                self.apply_on_top();
                self.refresh_state();
            }
            ID_OPT_AUTOSCROLL => {
                {
                    let mut s = self.s.borrow_mut();
                    s.autoscroll = !s.autoscroll;
                }
                self.refresh_state();
                self.sync();
            }
            ID_OPT_CLOCK => {
                {
                    let mut s = self.s.borrow_mut();
                    s.clock = !s.clock;
                }
                self.refresh_state();
            }
            ID_OPT_MILLIS => {
                {
                    let mut s = self.s.borrow_mut();
                    s.millis = !s.millis;
                }
                self.refresh_state();
            }
            ID_OPT_FONT => self.choose_font(),
            ID_OPT_ADMIN => {
                let wanted = self.s.borrow().clone();
                self.relaunch_elevated(&wanted);
            }
            ID_HELP_ABOUT => {
                let text = format!(
                    "{APP_NAME} {}\n\nCaptures OutputDebugString (this session and session 0) and kernel \
                     DbgPrint (through the Sysinternals DebugView driver when installed, ETW \
                     otherwise).\n\nRow marker: none = Win32, orange = Global, violet = Kernel, \
                     gray = loaded from file.",
                    env!("CARGO_PKG_VERSION")
                );
                message_box(self.hwnd.get(), &text, MB_OK | MB_ICONINFORMATION);
            }
            ID_HELP_DRIVER => dialogs::driver_dialog(self.hwnd.get()),
            ID_CTX_INCLUDE | ID_CTX_EXCLUDE | ID_CTX_HIGHLIGHT => self.quick_filter(id),
            _ => {}
        }
    }

    // ---- shutdown ---------------------------------------------------------------------

    /// Saves `s` with the current window layout.
    fn save_settings(&self, s: &Settings) {
        let hwnd = self.hwnd.get();
        let list = self.list.get();
        let dpi = self.dpi.get();
        let mut s = s.clone();
        let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        wp.length = size_of::<WINDOWPLACEMENT>() as u32;
        if unsafe { GetWindowPlacement(hwnd, &mut wp) } != 0 {
            let r = wp.rcNormalPosition;
            s.placement = Some((
                [r.left, r.top, r.right, r.bottom],
                wp.showCmd == SW_SHOWMAXIMIZED as u32,
            ));
        }
        for (c, width) in s.columns.iter_mut().enumerate() {
            let w = send(list, LVM_GETCOLUMNWIDTH, c, 0) as i32;
            *width = (w as i64 * 96 / dpi as i64) as i32;
        }
        s.save();
    }

    /// Stops capture and drains the pipeline (log file included).
    fn shutdown(&self) {
        unsafe {
            KillTimer(self.hwnd.get(), TIMER_SYNC);
            KillTimer(self.hwnd.get(), TIMER_STATUS);
        }
        *self.caps.borrow_mut() = Captures::default();
        drop(self.ingest.borrow_mut().take());
        drop(self.log.lock().expect("log").take());
    }
}

/// Message text for drawing: tabs to 4-column stops, control characters to spaces.
fn expand_for_display(text: &str, out: &mut Vec<u16>, max: usize) {
    let mut col = 0usize;
    let mut units = [0u16; 2];
    for c in text.chars() {
        if col >= max {
            break;
        }
        match c {
            '\t' => {
                let n = 4 - col % 4;
                out.extend(std::iter::repeat_n(b' ' as u16, n));
                col += n;
            }
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push(b' ' as u16);
                col += 1;
            }
            c => {
                out.extend_from_slice(c.encode_utf16(&mut units));
                col += 1;
            }
        }
    }
}

/// The system message font (Segoe UI) at `dpi`.
fn ui_font(dpi: u32) -> HFONT {
    let mut ncm: NONCLIENTMETRICSW = unsafe { std::mem::zeroed() };
    ncm.cbSize = size_of::<NONCLIENTMETRICSW>() as u32;
    unsafe {
        windows_sys::Win32::UI::HiDpi::SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS,
            ncm.cbSize,
            (&mut ncm as *mut NONCLIENTMETRICSW).cast(),
            0,
            dpi,
        );
        windows_sys::Win32::Graphics::Gdi::CreateFontIndirectW(&ncm.lfMessageFont)
    }
}

fn add_item(menu: HMENU, id: u16, text: &str) {
    let t = wide(text);
    unsafe { AppendMenuW(menu, MF_STRING, id as usize, t.as_ptr()) };
}

fn build_menu() -> HMENU {
    unsafe {
        let bar = CreateMenu();
        let popup = |title: &str, items: &[(u16, &str)]| {
            let m = CreatePopupMenu();
            for &(id, text) in items {
                if id == 0 {
                    AppendMenuW(m, MF_SEPARATOR, 0, std::ptr::null());
                } else {
                    add_item(m, id, text);
                }
            }
            let t = wide(title);
            AppendMenuW(bar, MF_POPUP, m as usize, t.as_ptr());
        };
        popup(
            "&File",
            &[
                (ID_FILE_OPEN, "&Open...\tCtrl+O"),
                (ID_FILE_SAVE, "&Save\tCtrl+S"),
                (ID_FILE_SAVEAS, "Save &As..."),
                (0, ""),
                (ID_FILE_LOG, "&Log to File..."),
                (ID_FILE_ROTATION, "Log &Rotation..."),
                (0, ""),
                (ID_FILE_EXIT, "E&xit"),
            ],
        );
        popup(
            "&Edit",
            &[
                (ID_EDIT_COPY, "&Copy\tCtrl+C"),
                (ID_EDIT_SELECTALL, "Select A&ll"),
                (0, ""),
                (ID_EDIT_FIND, "&Find...\tCtrl+F"),
                (ID_EDIT_FINDNEXT, "Find &Next\tF3"),
                (ID_EDIT_FINDPREV, "Find &Previous\tShift+F3"),
                (0, ""),
                (ID_EDIT_CLEAR, "C&lear Display\tCtrl+X"),
                (0, ""),
                (ID_EDIT_FILTER, "Filter / &Highlight...\tCtrl+L"),
                (ID_EDIT_LIMIT, "History &Limit...\tCtrl+H"),
            ],
        );
        popup(
            "&Capture",
            &[
                (ID_CAP_EVENTS, "Capture &Events\tCtrl+E"),
                (0, ""),
                (ID_CAP_WIN32, "Capture &Win32\tCtrl+W"),
                (ID_CAP_GLOBAL, "Capture &Global Win32"),
                (ID_CAP_KERNEL, "Capture &Kernel\tCtrl+K"),
                (ID_CAP_VERBOSE, "Enable &Verbose Kernel Output"),
                (0, ""),
                (ID_CAP_MERGE, "&Merge Partial Lines"),
            ],
        );
        let mut options: Vec<(u16, &str)> = vec![
            (ID_OPT_ONTOP, "Always on &Top"),
            (ID_OPT_AUTOSCROLL, "&Autoscroll\tCtrl+A"),
            (0, ""),
            (ID_OPT_CLOCK, "&Clock Time\tCtrl+T"),
            (ID_OPT_MILLIS, "Show &Milliseconds"),
            (0, ""),
            (ID_OPT_FONT, "&Font..."),
        ];
        if !is_elevated() {
            options.extend([(0, ""), (ID_OPT_ADMIN, "&Restart as Administrator")]);
        }
        popup("&Options", &options);
        popup(
            "&Help",
            &[
                (ID_HELP_DRIVER, "Kernel &Driver Setup..."),
                (0, ""),
                (ID_HELP_ABOUT, "&About"),
            ],
        );
        bar
    }
}

fn accelerators() -> HACCEL {
    let ctrl = FVIRTKEY | FCONTROL;
    let key = |k: u8| k as u16;
    let table = [
        ACCEL {
            fVirt: ctrl,
            key: key(b'O'),
            cmd: ID_FILE_OPEN,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'S'),
            cmd: ID_FILE_SAVE,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'C'),
            cmd: ID_EDIT_COPY,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'F'),
            cmd: ID_EDIT_FIND,
        },
        ACCEL {
            fVirt: FVIRTKEY,
            key: VK_F3,
            cmd: ID_EDIT_FINDNEXT,
        },
        ACCEL {
            fVirt: FVIRTKEY | FSHIFT,
            key: VK_F3,
            cmd: ID_EDIT_FINDPREV,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'X'),
            cmd: ID_EDIT_CLEAR,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'L'),
            cmd: ID_EDIT_FILTER,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'H'),
            cmd: ID_EDIT_LIMIT,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'E'),
            cmd: ID_CAP_EVENTS,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'W'),
            cmd: ID_CAP_WIN32,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'K'),
            cmd: ID_CAP_KERNEL,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'A'),
            cmd: ID_OPT_AUTOSCROLL,
        },
        ACCEL {
            fVirt: ctrl,
            key: key(b'T'),
            cmd: ID_OPT_CLOCK,
        },
    ];
    unsafe { CreateAcceleratorTableW(table.as_ptr(), table.len() as i32) }
}

unsafe extern "system" fn list_subclass(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    if msg == WM_NOTIFY && dark::enabled() {
        let h = unsafe { &*(lp as *const NMHDR) };
        if h.code == NM_CUSTOMDRAW && h.hwndFrom == send(hwnd, LVM_GETHEADER, 0, 0) as HWND {
            return dark::header_custom_draw(unsafe { &*(lp as *const NMCUSTOMDRAW) });
        }
    }
    let r = unsafe { DefSubclassProc(hwnd, msg, wp, lp) };
    let user_scroll = match msg {
        WM_MOUSEWHEEL | WM_VSCROLL => true,
        WM_KEYDOWN => matches!(
            wp as u16,
            VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT | VK_HOME | VK_END
        ),
        _ => false,
    };
    if user_scroll {
        let app = unsafe { &*(data as *const App) };
        app.after_user_scroll();
    }
    r
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lp as *const CREATESTRUCTW);
            // `as _`: windows-sys maps this to `SetWindowLongW` (i32) on 32-bit targets.
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as _);
            let app = &*(cs.lpCreateParams as *const App);
            app.hwnd.set(hwnd);
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const App;
        let Some(app) = ptr.as_ref() else {
            return DefWindowProcW(hwnd, msg, wp, lp);
        };
        if let Some(r) = dark::menu_bar_message(hwnd, msg, wp, lp) {
            return r;
        }
        match msg {
            WM_CREATE => app.on_create(hwnd),
            WM_SIZE => app.layout(),
            WM_SETFOCUS => {
                SetFocus(app.list.get());
            }
            WM_TIMER => match wp {
                TIMER_SYNC => app.sync(),
                TIMER_STATUS => app.update_status(),
                _ => {}
            },
            WM_NOTIFY => return app.on_notify(lp as *const NMHDR),
            WM_COMMAND => app.on_command(loword(wp)),
            WM_CONTEXTMENU if wp as HWND == app.list.get() => {
                app.context_menu(lp as i16 as i32, (lp >> 16) as i16 as i32);
            }
            WM_DPICHANGED => app.on_dpi_changed(hiword(wp) as u32, &*(lp as *const RECT)),
            WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
                app.theme.set(Theme::current());
                send(
                    app.list.get(),
                    LVM_SETBKCOLOR,
                    0,
                    app.theme.get().bg as isize,
                );
                app.rebuild_toolbar_images();
                InvalidateRect(app.list.get(), std::ptr::null(), 1);
            }
            WM_TIMECHANGE => app.clock.set(LocalClock::new()),
            WM_SETTINGCHANGE => {
                app.clock.set(LocalClock::new());
                app.theme.set(Theme::current());
            }
            WM_CLOSE => {
                app.save_settings(&app.s.borrow());
                app.shutdown();
                DestroyWindow(hwnd);
            }
            // Logoff or shutdown: the process ends after this returns, so release the
            // captures (and the driver service) now.
            WM_ENDSESSION if wp != 0 => {
                app.save_settings(&app.s.borrow());
                app.shutdown();
            }
            WM_DESTROY => PostQuitMessage(0),
            m if m == app.find.msg && m != 0 => app.on_find_msg(lp as *const FINDREPLACEW),
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        0
    }
}

use windows_sys::Win32::UI::Input::KeyboardAndMouse::SetFocus;

/// DebugView-style switches: /k kernel, /g global, /v verbose, /l <file> log to file.
fn apply_args(s: &mut Settings, mut args: impl Iterator<Item = String>) -> Option<PathBuf> {
    let mut log = None;
    while let Some(a) = args.next() {
        let o = match a.to_ascii_lowercase().trim_start_matches(['/', '-']) {
            "k" => CapOption::Kernel,
            "g" => CapOption::Global,
            "v" => CapOption::Verbose,
            "l" => {
                log = args.next().map(PathBuf::from);
                continue;
            }
            _ => continue,
        };
        s.set(o, true);
        s.capture = true;
    }
    log
}

/// The switches [`apply_args`] reads back in an elevated instance. The saved settings are
/// not enough: they do not name the log, and another administrator account has its own.
fn relaunch_args(s: &Settings, log: Option<&Path>) -> String {
    let mut args = Vec::new();
    if s.capture {
        for (on, switch) in [
            (s.cap_kernel, "/k"),
            (s.cap_global, "/g"),
            (s.verbose, "/v"),
        ] {
            if on {
                args.push(switch.to_owned());
            }
        }
    }
    if let Some(path) = log {
        args.push(format!("/l \"{}\"", path.display()));
    }
    args.join(" ")
}

fn main() {
    if let Some(code) = dbgview_core::dbgv::guard_entry() {
        std::process::exit(code);
    }
    let mut settings = Settings::load();
    let log_arg = apply_args(&mut settings, std::env::args().skip(1));
    dark::init();
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_BAR_CLASSES,
        };
        InitCommonControlsEx(&icc);
        let hinst = App::hinst();
        let dpi = GetDpiForSystem();
        let icon = |size: i32| {
            LoadImageW(
                hinst,
                1 as PCWSTR,
                IMAGE_ICON,
                GetSystemMetricsForDpi(size, dpi),
                GetSystemMetricsForDpi(size + 1, dpi),
                0,
            )
        };
        let class = w!("DebugViewRs");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hIcon: icon(SM_CXICON) as HICON,
            hIconSm: icon(SM_CXSMICON) as HICON,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: if dark::enabled() {
                CreateSolidBrush(dark::CHROME)
            } else {
                (COLOR_WINDOW + 1) as usize as HBRUSH
            },
            lpszClassName: class,
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);

        let placement = settings.placement;
        let app = Box::into_raw(Box::new(App::new(settings)));
        if let Some(path) = log_arg {
            (*app).start_log(&path);
        }
        let hwnd = CreateWindowExW(
            0,
            class,
            wide(APP_NAME).as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            scale(1100, dpi),
            scale(720, dpi),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            app as *const core::ffi::c_void,
        );
        if hwnd.is_null() {
            drop(Box::from_raw(app));
            return;
        }
        match placement {
            Some((r, maximized)) => {
                let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
                wp.length = size_of::<WINDOWPLACEMENT>() as u32;
                wp.showCmd = if maximized {
                    SW_SHOWMAXIMIZED
                } else {
                    SW_SHOWNORMAL
                } as u32;
                wp.rcNormalPosition = RECT {
                    left: r[0],
                    top: r[1],
                    right: r[2],
                    bottom: r[3],
                };
                SetWindowPlacement(hwnd, &wp);
            }
            None => {
                ShowWindow(hwnd, SW_SHOWNORMAL);
            }
        }
        // Only now: a failure may ask to restart elevated, which saves the window layout.
        (*app).apply_capture();

        let accel = accelerators();
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            let find = (*app).find.dlg.get();
            if !find.is_null() && IsDialogMessageW(find, &msg) != 0 {
                continue;
            }
            // Accelerators only when focus is in the main window, not in a dialog.
            let focus = GetFocus();
            if (focus.is_null() || GetAncestor(focus, GA_ROOT) == hwnd)
                && TranslateAcceleratorW(hwnd, accel, &msg) != 0
            {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        drop(Box::from_raw(app));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `apply_args` on a command line split the way the new process splits it.
    fn reparse(args: &str) -> (Settings, Option<PathBuf>) {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
        let line = wide(&format!("dbgview.exe {args}"));
        let mut n = 0;
        let argv = unsafe { CommandLineToArgvW(line.as_ptr(), &mut n) };
        assert!(!argv.is_null());
        let split: Vec<String> = (1..n as usize)
            .map(|i| unsafe {
                let p = *argv.add(i);
                let len = (0..).take_while(|&k| *p.add(k) != 0).count();
                String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
            })
            .collect();
        unsafe { LocalFree(argv.cast()) };
        let mut s = Settings {
            capture: false,
            ..Settings::default()
        };
        let log = apply_args(&mut s, split.into_iter());
        (s, log)
    }

    #[test]
    fn elevated_instance_gets_the_sources_and_the_log() {
        let log = Path::new(r"C:\my logs\capture.log");
        let wanted = Settings {
            cap_global: true,
            cap_kernel: true,
            ..Settings::default()
        };
        let (s, path) = reparse(&relaunch_args(&wanted, Some(log)));
        assert!(s.capture && s.cap_global && s.cap_kernel && !s.verbose);
        assert_eq!(path.as_deref(), Some(log));
    }

    #[test]
    fn verbose_switch_captures_kernel_output() {
        let (s, _) = reparse("/v");
        assert!(s.capture && s.cap_kernel && s.verbose);
    }

    #[test]
    fn missing_rights_keep_the_choice_for_the_elevated_instance() {
        if is_elevated() {
            eprintln!("skipped: would start a real kernel capture");
            return;
        }
        let app = App::new(Settings {
            cap_local: false,
            cap_kernel: true,
            verbose: true,
            ..Settings::default()
        });
        let (errors, denied) = app.update_captures();
        assert_eq!((errors.len(), denied), (1, vec![CapOption::Kernel]));
        let s = app.s.borrow();
        assert!(!s.enabled(CapOption::Kernel, app.failed.get()));
        let (elevated, _) = reparse(&relaunch_args(&s, None));
        assert!(elevated.cap_kernel && elevated.verbose);
        drop(s);
        // Refusing the elevation restarts the other sources without a second question.
        assert_eq!(app.update_captures(), (vec![], vec![]));
    }

    #[test]
    fn another_reader_does_not_switch_win32_capture_off_for_good() {
        let app = App::new(Settings::default());
        let tx = app.ingest.borrow().as_ref().unwrap().sender();
        // Fails when a reader already runs in this session, which serves just as well.
        let _reader = DbwinCapture::start(Source::Local, tx);
        let (errors, denied) = app.update_captures();
        assert_eq!((errors.len(), denied.len()), (1, 0));
        let s = app.s.borrow();
        assert!(!s.enabled(CapOption::Local, app.failed.get()));
        assert!(s.cap_local, "the saved choice stays");
    }

    #[test]
    fn loading_a_log_forgets_the_save_path_and_only_pauses_capture() {
        let path = std::env::temp_dir().join(format!("dbgview-rs-load-{}.log", std::process::id()));
        std::fs::write(&path, "1\t0.5\t[7] loaded\r\n").unwrap();
        let app = App::new(Settings::default());
        *app.save_path.borrow_mut() = Some("earlier.log".into());
        app.load(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(app.store.read().unwrap().total(), 1);
        assert_eq!(*app.save_path.borrow(), None);
        assert!(!app.capturing());
        assert!(app.s.borrow().capture, "the next start captures again");
    }
}
