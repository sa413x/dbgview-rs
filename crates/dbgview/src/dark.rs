//! Always-dark UI.
//!
//! Win32 controls have no public dark mode, so this does what Explorer and Notepad++ do:
//! the immersive dark title bar (DWM), the undocumented uxtheme exports that turn popup
//! menus and system scrollbars dark (Windows 10 1809+), the `DarkMode_*` visual style
//! classes, and own painting where no dark style exists (menu bar, toolbar, status bar,
//! check boxes, dialog colors). High contrast keeps the system look.

use std::sync::LazyLock;

use dbgview_core::win::{ntdll_proc, wide};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DT_CALCRECT, DT_CENTER,
    DT_END_ELLIPSIS, DT_HIDEPREFIX, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
    DrawFocusRect, DrawTextW, EndPaint, FillRect, GetStockObject, GetWindowDC, HDC, HFONT,
    InflateRect, InvalidateRect, MapWindowPoints, NULL_PEN, OffsetRect, PAINTSTRUCT, ReleaseDC,
    RoundRect, SRCCOPY, SelectObject, SetBkColor, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::Controls::{
    BP_CHECKBOX, BP_RADIOBUTTON, BST_CHECKED, BTNS_SEP, CDDS_ITEMPREPAINT, CDDS_POSTPAINT,
    CDDS_PREPAINT, CDIS_CHECKED, CDIS_HOT, CDIS_SELECTED, CDRF_DODEFAULT, CDRF_NOTIFYITEMDRAW,
    CDRF_NOTIFYPOSTPAINT, CDRF_SKIPDEFAULT, CloseThemeData, DRAWITEMSTRUCT, DrawThemeBackground,
    GetThemePartSize, HIMAGELIST, ILD_TRANSPARENT, ImageList_Draw, ImageList_GetIconSize,
    NMCUSTOMDRAW, NMTBCUSTOMDRAW, ODS_DISABLED, ODS_GRAYED, ODS_HOTLIGHT, ODS_INACTIVE,
    ODS_NOACCEL, ODS_SELECTED, OpenThemeData, SB_GETPARTS, SB_GETRECT, SB_GETTEXTLENGTHW,
    SB_GETTEXTW, SetWindowTheme, TB_BUTTONCOUNT, TB_GETBITMAP, TB_GETBUTTON, TB_GETITEMRECT,
    TBBUTTON, TS_DRAW,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, IsWindowEnabled};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_GETSTATE, BM_SETCHECK, BM_SETSTATE, BS_3STATE, BS_AUTO3STATE, BS_AUTOCHECKBOX,
    BS_AUTORADIOBUTTON, BS_CHECKBOX, BS_DEFPUSHBUTTON, BS_GROUPBOX, BS_PUSHBUTTON, BS_RADIOBUTTON,
    BS_TYPEMASK, BST_PUSHED, DefWindowProcW, EnumChildWindows, GWL_STYLE, GetClassNameW,
    GetClientRect, GetMenuBarInfo, GetMenuItemInfoW, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, MENUBARINFO, MENUITEMINFOW, MIIM_STRING, OBJID_MENU,
    SPI_GETHIGHCONTRAST, SendMessageW, SystemParametersInfoW, UISF_HIDEACCEL, UISF_HIDEFOCUS,
    WM_CTLCOLORBTN, WM_CTLCOLORDLG, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC,
    WM_ENABLE, WM_ERASEBKGND, WM_GETFONT, WM_INITDIALOG, WM_KILLFOCUS, WM_NCACTIVATE, WM_NCPAINT,
    WM_PAINT, WM_QUERYUISTATE, WM_SETFOCUS, WM_SETTEXT, WM_UPDATEUISTATE,
};

use crate::settings::rgb;
use crate::ui::{brush, scale};

// ---- palette ---------------------------------------------------------------------------

/// Menu bar, toolbar, status bar and dialogs: the Windows 11 dark caption color, so the
/// title bar and the bars below it read as one surface.
pub const CHROME: u32 = rgb(0x20, 0x20, 0x20);
/// Log list and text fields.
pub const SURFACE: u32 = rgb(0x19, 0x19, 0x19);
pub const TEXT: u32 = rgb(0xE4, 0xE4, 0xE4);
pub const TEXT_DIM: u32 = rgb(0x8C, 0x8C, 0x8C);
pub const BORDER: u32 = rgb(0x3A, 0x3A, 0x3A);
const HOT: u32 = rgb(0x2E, 0x2E, 0x2E);
const PRESSED: u32 = rgb(0x3D, 0x3D, 0x3D);
const CHECKED: u32 = rgb(0x35, 0x35, 0x35);
const CHECKED_HOT: u32 = rgb(0x42, 0x42, 0x42);

pub fn high_contrast() -> bool {
    let mut hc: HIGHCONTRASTW = unsafe { std::mem::zeroed() };
    hc.cbSize = size_of::<HIGHCONTRASTW>() as u32;
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            (&mut hc as *mut HIGHCONTRASTW).cast(),
            0,
        )
    } != 0;
    ok && hc.dwFlags & HCF_HIGHCONTRASTON != 0
}

/// Decided once at startup: switching high contrast on later takes a restart.
static ENABLED: LazyLock<bool> = LazyLock::new(|| !high_contrast());

pub fn enabled() -> bool {
    *ENABLED
}

// ---- process and window setup ------------------------------------------------------------

fn os_build() -> u32 {
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        csd: [u16; 128],
    }
    type RtlGetVersion = unsafe extern "system" fn(*mut OsVersionInfo) -> i32;
    let Some(f) = ntdll_proc(b"RtlGetVersion\0") else {
        return 0;
    };
    let mut v: OsVersionInfo = unsafe { std::mem::zeroed() };
    v.size = size_of::<OsVersionInfo>() as u32;
    let get = unsafe { std::mem::transmute::<*const core::ffi::c_void, RtlGetVersion>(f) };
    if unsafe { get(&mut v) } < 0 {
        0
    } else {
        v.build
    }
}

/// Dark popup menus and system scrollbars for the whole process. Call before creating
/// any window.
pub fn init() {
    // The ordinals below mean something else before Windows 10 1809.
    if !enabled() || os_build() < 17763 {
        return;
    }
    let name = wide("uxtheme.dll");
    unsafe {
        let ux = LoadLibraryExW(
            name.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if ux.is_null() {
            return;
        }
        type Proc = unsafe extern "system" fn() -> isize;
        // #135 SetPreferredAppMode (AllowDarkModeForApp(BOOL) on 1809), #136 FlushMenuThemes.
        if let Some(f) = GetProcAddress(ux, 135 as *const u8) {
            let set = std::mem::transmute::<Proc, unsafe extern "system" fn(i32) -> i32>(f);
            set(2); // ForceDark
        }
        if let Some(f) = GetProcAddress(ux, 136 as *const u8) {
            let flush = std::mem::transmute::<Proc, unsafe extern "system" fn()>(f);
            flush();
        }
    }
}

/// Dark caption for a top-level window or dialog.
pub fn title_bar(hwnd: HWND) {
    if !enabled() {
        return;
    }
    let on: i32 = 1;
    let set =
        |attr: u32| unsafe { DwmSetWindowAttribute(hwnd, attr, (&on as *const i32).cast(), 4) };
    // Attribute 19 before Windows 10 20H1.
    if set(DWMWA_USE_IMMERSIVE_DARK_MODE as u32) < 0 {
        set(19);
    }
}

/// Applies a visual style class such as `DarkMode_Explorer` (dark scrollbars).
pub fn set_theme(hwnd: HWND, class: &str) {
    if enabled() {
        let c = wide(class);
        unsafe { SetWindowTheme(hwnd, c.as_ptr(), std::ptr::null()) };
    }
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn round_rect(hdc: HDC, rc: &RECT, color: u32, radius: i32) {
    unsafe {
        let pen = SelectObject(hdc, GetStockObject(NULL_PEN));
        let old = SelectObject(hdc, brush(color));
        // A null pen draws one pixel short on the right and bottom.
        RoundRect(
            hdc,
            rc.left,
            rc.top,
            rc.right + 1,
            rc.bottom + 1,
            radius,
            radius,
        );
        SelectObject(hdc, old);
        SelectObject(hdc, pen);
    }
}

// ---- menu bar ----------------------------------------------------------------------------

// Undocumented messages Explorer's own menu bar painting goes through.
const WM_UAHDRAWMENU: u32 = 0x0091;
const WM_UAHDRAWMENUITEM: u32 = 0x0092;

#[repr(C)]
struct UahMenu {
    hmenu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    hdc: HDC,
    flags: u32,
}

#[repr(C)]
struct UahDrawMenuItem {
    dis: DRAWITEMSTRUCT,
    um: UahMenu,
    position: i32,
}

/// Menu bar rectangle in window coordinates.
fn menu_bar_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut mbi: MENUBARINFO = std::mem::zeroed();
        mbi.cbSize = size_of::<MENUBARINFO>() as u32;
        if GetMenuBarInfo(hwnd, OBJID_MENU, 0, &mut mbi) == 0 {
            return None;
        }
        let mut wr: RECT = std::mem::zeroed();
        GetWindowRect(hwnd, &mut wr);
        let mut rc = mbi.rcBar;
        OffsetRect(&mut rc, -wr.left, -wr.top);
        Some(rc)
    }
}

/// Covers the light line the system draws between the menu bar and the client area.
fn cover_menu_line(hwnd: HWND) {
    if menu_bar_rect(hwnd).is_none() {
        return;
    }
    unsafe {
        let mut client: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut client);
        MapWindowPoints(
            hwnd,
            std::ptr::null_mut(),
            (&mut client as *mut RECT).cast::<POINT>(),
            2,
        );
        let mut wr: RECT = std::mem::zeroed();
        GetWindowRect(hwnd, &mut wr);
        OffsetRect(&mut client, -wr.left, -wr.top);
        let line = RECT {
            left: client.left,
            top: client.top - 1,
            right: client.right,
            bottom: client.top,
        };
        let dc = GetWindowDC(hwnd);
        FillRect(dc, &line, brush(CHROME));
        ReleaseDC(hwnd, dc);
    }
}

/// Paints the menu bar of a top-level window; `None` for messages it does not handle.
pub fn menu_bar_message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if !enabled() {
        return None;
    }
    unsafe {
        match msg {
            WM_UAHDRAWMENU => {
                let um = &*(lp as *const UahMenu);
                let rc = menu_bar_rect(hwnd)?;
                FillRect(um.hdc, &rc, brush(CHROME));
                Some(1)
            }
            WM_UAHDRAWMENUITEM => {
                let mi = &*(lp as *const UahDrawMenuItem);
                let mut text = [0u16; 128];
                let mut info: MENUITEMINFOW = std::mem::zeroed();
                info.cbSize = size_of::<MENUITEMINFOW>() as u32;
                info.fMask = MIIM_STRING;
                info.dwTypeData = text.as_mut_ptr();
                info.cch = text.len() as u32 - 1;
                GetMenuItemInfoW(mi.um.hmenu, mi.position as u32, 1, &mut info);
                let s = mi.dis.itemState;
                let bg = if s & ODS_SELECTED != 0 {
                    PRESSED
                } else if s & ODS_HOTLIGHT != 0 {
                    HOT
                } else {
                    CHROME
                };
                let fg = if s & (ODS_INACTIVE | ODS_GRAYED | ODS_DISABLED) != 0 {
                    TEXT_DIM
                } else {
                    TEXT
                };
                let hdc = mi.dis.hDC;
                let mut rc = mi.dis.rcItem;
                FillRect(hdc, &rc, brush(bg));
                let mut flags = DT_CENTER | DT_SINGLELINE | DT_VCENTER;
                if s & ODS_NOACCEL != 0 {
                    flags |= DT_HIDEPREFIX;
                }
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, fg);
                DrawTextW(hdc, text.as_ptr(), info.cch as i32, &mut rc, flags);
                Some(1)
            }
            WM_NCPAINT | WM_NCACTIVATE => {
                let r = DefWindowProcW(hwnd, msg, wp, lp);
                cover_menu_line(hwnd);
                Some(r)
            }
            _ => None,
        }
    }
}

// ---- toolbar, list header, status bar ------------------------------------------------------

/// Toolbar custom draw: flat background, rounded hot/checked/pressed buttons and
/// separators in the border color.
pub fn toolbar_custom_draw(cd: &NMTBCUSTOMDRAW, images: HIMAGELIST, radius: i32) -> LRESULT {
    let n = &cd.nmcd;
    let tb = n.hdr.hwndFrom;
    unsafe {
        match n.dwDrawStage {
            CDDS_PREPAINT => {
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(tb, &mut rc);
                FillRect(n.hdc, &rc, brush(CHROME));
                (CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as LRESULT
            }
            CDDS_ITEMPREPAINT => {
                let s = n.uItemState;
                let bg = if s & CDIS_SELECTED != 0 {
                    Some(PRESSED)
                } else if s & CDIS_CHECKED != 0 {
                    Some(if s & CDIS_HOT != 0 {
                        CHECKED_HOT
                    } else {
                        CHECKED
                    })
                } else if s & CDIS_HOT != 0 {
                    Some(HOT)
                } else {
                    None
                };
                let rc = n.rc;
                if let Some(bg) = bg {
                    round_rect(n.hdc, &rc, bg, radius);
                }
                let image = SendMessageW(tb, TB_GETBITMAP, n.dwItemSpec, 0) as i32;
                let (mut w, mut h) = (0, 0);
                ImageList_GetIconSize(images, &mut w, &mut h);
                ImageList_Draw(
                    images,
                    image,
                    n.hdc,
                    rc.left + (rc.right - rc.left - w) / 2,
                    rc.top + (rc.bottom - rc.top - h) / 2,
                    ILD_TRANSPARENT,
                );
                CDRF_SKIPDEFAULT as LRESULT
            }
            CDDS_POSTPAINT => {
                let count = SendMessageW(tb, TB_BUTTONCOUNT, 0, 0).max(0) as usize;
                for i in 0..count {
                    let mut b: TBBUTTON = std::mem::zeroed();
                    SendMessageW(tb, TB_GETBUTTON, i, (&mut b as *mut TBBUTTON) as isize);
                    if b.fsStyle as u32 & BTNS_SEP == 0 {
                        continue;
                    }
                    let mut r: RECT = std::mem::zeroed();
                    SendMessageW(tb, TB_GETITEMRECT, i, (&mut r as *mut RECT) as isize);
                    FillRect(n.hdc, &r, brush(CHROME));
                    let x = (r.left + r.right) / 2;
                    let pad = (r.bottom - r.top) / 4;
                    let line = RECT {
                        left: x,
                        top: r.top + pad,
                        right: x + 1,
                        bottom: r.bottom - pad,
                    };
                    FillRect(n.hdc, &line, brush(BORDER));
                }
                CDRF_DODEFAULT as LRESULT
            }
            _ => CDRF_DODEFAULT as LRESULT,
        }
    }
}

/// Light header text on the `DarkMode_ItemsView` header style.
pub fn header_custom_draw(cd: &NMCUSTOMDRAW) -> LRESULT {
    match cd.dwDrawStage {
        CDDS_PREPAINT => CDRF_NOTIFYITEMDRAW as LRESULT,
        CDDS_ITEMPREPAINT => {
            unsafe { SetTextColor(cd.hdc, TEXT) };
            CDRF_DODEFAULT as LRESULT
        }
        _ => CDRF_DODEFAULT as LRESULT,
    }
}

/// Paints a status bar (it has no dark style): texts and part separators.
pub fn status_bar(sb: HWND) {
    if enabled() {
        unsafe { SetWindowSubclass(sb, Some(status_proc), 1, 0) };
    }
}

unsafe extern "system" fn status_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_status(hwnd);
            0
        }
        _ => unsafe { DefSubclassProc(hwnd, msg, wp, lp) },
    }
}

fn paint_status(hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        let (w, h) = (rc.right.max(1), rc.bottom.max(1));
        let mem = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem, bmp);
        FillRect(mem, &rc, brush(CHROME));
        let top = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: 1,
        };
        FillRect(mem, &top, brush(BORDER));
        let font = SendMessageW(hwnd, WM_GETFONT, 0, 0) as HFONT;
        let old_font = SelectObject(mem, font);
        SetBkMode(mem, TRANSPARENT as i32);
        SetTextColor(mem, TEXT);
        let pad = scale(6, GetDpiForWindow(hwnd));
        let parts = SendMessageW(hwnd, SB_GETPARTS, 0, 0).max(0) as usize;
        let mut buf: Vec<u16> = Vec::new();
        for i in 0..parts {
            let mut r: RECT = std::mem::zeroed();
            SendMessageW(hwnd, SB_GETRECT, i, (&mut r as *mut RECT) as isize);
            let len = (SendMessageW(hwnd, SB_GETTEXTLENGTHW, i, 0) & 0xFFFF) as usize;
            buf.clear();
            buf.resize(len + 1, 0);
            SendMessageW(hwnd, SB_GETTEXTW, i, buf.as_mut_ptr() as isize);
            let mut t = RECT {
                left: r.left + pad,
                right: r.right - pad,
                ..r
            };
            DrawTextW(
                mem,
                buf.as_ptr(),
                len as i32,
                &mut t,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            if i + 1 < parts {
                let sep = RECT {
                    left: r.right - 1,
                    top: r.top + 4,
                    right: r.right,
                    bottom: r.bottom - 3,
                };
                FillRect(mem, &sep, brush(BORDER));
            }
        }
        BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
        SelectObject(mem, old_font);
        SelectObject(mem, old_bmp);
        DeleteObject(bmp);
        DeleteDC(mem);
        EndPaint(hwnd, &ps);
    }
}

// ---- dialogs -----------------------------------------------------------------------------

/// Dark caption and control styles for a dialog; call from `WM_INITDIALOG`.
pub fn init_dialog(dlg: HWND) {
    if !enabled() {
        return;
    }
    title_bar(dlg);
    unsafe { EnumChildWindows(dlg, Some(theme_child), 0) };
}

unsafe extern "system" fn theme_child(h: HWND, _: LPARAM) -> windows_sys::core::BOOL {
    match class_of(h).as_str() {
        "Button" => match unsafe { GetWindowLongW(h, GWL_STYLE) } & BS_TYPEMASK {
            BS_PUSHBUTTON | BS_DEFPUSHBUTTON => set_theme(h, "DarkMode_Explorer"),
            BS_CHECKBOX | BS_AUTOCHECKBOX | BS_3STATE | BS_AUTO3STATE | BS_RADIOBUTTON
            | BS_AUTORADIOBUTTON | BS_GROUPBOX => {
                // Themed buttons ignore text colors: paint them (glyph from the theme).
                set_theme(h, "DarkMode_Explorer");
                unsafe { SetWindowSubclass(h, Some(button_proc), 2, 0) };
            }
            _ => {}
        },
        "Edit" | "ComboBox" => set_theme(h, "DarkMode_CFD"),
        "ListBox" | "ScrollBar" => set_theme(h, "DarkMode_Explorer"),
        _ => {}
    }
    1
}

/// `WM_CTLCOLOR*` for a dialog procedure: the brush to return, `None` to pass on.
pub fn dialog_ctlcolor(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<isize> {
    if !enabled() {
        return None;
    }
    let (fg, bg) = match msg {
        WM_CTLCOLORDLG => return Some(brush(CHROME) as isize),
        // Read-only edit fields ask with WM_CTLCOLORSTATIC too.
        WM_CTLCOLORSTATIC if class_of(lp as HWND) == "Edit" => (TEXT, SURFACE),
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => (TEXT, CHROME),
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => (TEXT, SURFACE),
        _ => return None,
    };
    let hdc = wp as HDC;
    unsafe {
        SetTextColor(hdc, fg);
        SetBkColor(hdc, bg);
    }
    Some(brush(bg) as isize)
}

/// Hook for common dialogs (`FR_ENABLEHOOK` and friends) that makes them dark.
pub unsafe extern "system" fn dialog_hook(dlg: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> usize {
    if msg == WM_INITDIALOG {
        init_dialog(dlg);
        return 1;
    }
    dialog_ctlcolor(msg, wp, lp).map_or(0, |b| b as usize)
}

unsafe extern "system" fn button_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_button(hwnd);
            0
        }
        // The default procedure paints these state changes directly: repaint over it.
        BM_SETCHECK | BM_SETSTATE | WM_SETFOCUS | WM_KILLFOCUS | WM_ENABLE | WM_SETTEXT
        | WM_UPDATEUISTATE => unsafe {
            let r = DefSubclassProc(hwnd, msg, wp, lp);
            InvalidateRect(hwnd, std::ptr::null(), 0);
            r
        },
        _ => unsafe { DefSubclassProc(hwnd, msg, wp, lp) },
    }
}

/// Check box, radio button or group box in dark colors.
fn paint_button(hwnd: HWND) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(hwnd, &mut rc);
        let kind = GetWindowLongW(hwnd, GWL_STYLE) & BS_TYPEMASK;
        let enabled = IsWindowEnabled(hwnd) != 0;
        let ui = SendMessageW(hwnd, WM_QUERYUISTATE, 0, 0) as u32;
        let mut text = vec![0u16; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
        let len = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32);
        let font = SendMessageW(hwnd, WM_GETFONT, 0, 0) as HFONT;
        let old_font = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, if enabled { TEXT } else { TEXT_DIM });
        let mut flags = DT_SINGLELINE;
        if ui & UISF_HIDEACCEL != 0 {
            flags |= DT_HIDEPREFIX;
        }
        let dpi = GetDpiForWindow(hwnd);
        FillRect(hdc, &rc, brush(CHROME));
        if kind == BS_GROUPBOX {
            let mut tr = RECT {
                left: rc.left + scale(8, dpi),
                ..rc
            };
            DrawTextW(hdc, text.as_ptr(), len, &mut tr, flags | DT_CALCRECT);
            let mid = rc.top + (tr.bottom - tr.top) / 2;
            let gap = scale(3, dpi);
            let b = brush(BORDER);
            let line = |l: i32, t: i32, r: i32, btm: i32| {
                FillRect(
                    hdc,
                    &RECT {
                        left: l,
                        top: t,
                        right: r,
                        bottom: btm,
                    },
                    b,
                );
            };
            line(rc.left, mid, tr.left - gap, mid + 1);
            line(tr.right + gap, mid, rc.right, mid + 1);
            line(rc.left, mid, rc.left + 1, rc.bottom);
            line(rc.right - 1, mid, rc.right, rc.bottom);
            line(rc.left, rc.bottom - 1, rc.right, rc.bottom);
            DrawTextW(hdc, text.as_ptr(), len, &mut tr, flags);
        } else {
            let radio = kind == BS_RADIOBUTTON || kind == BS_AUTORADIOBUTTON;
            let checked = SendMessageW(hwnd, BM_GETCHECK, 0, 0) as u32 == BST_CHECKED;
            let pushed = SendMessageW(hwnd, BM_GETSTATE, 0, 0) as u32 & BST_PUSHED != 0;
            let part = if radio { BP_RADIOBUTTON } else { BP_CHECKBOX };
            // CBS_*/RBS_*: 1 normal, 3 pressed, 4 disabled; +4 when checked.
            let state = if checked { 5 } else { 1 }
                + if !enabled {
                    3
                } else if pushed {
                    2
                } else {
                    0
                };
            let class = wide("Button");
            let theme = OpenThemeData(hwnd, class.as_ptr());
            let mut size = SIZE {
                cx: scale(13, dpi),
                cy: scale(13, dpi),
            };
            if theme != 0 {
                GetThemePartSize(
                    theme,
                    hdc,
                    part,
                    state,
                    std::ptr::null(),
                    TS_DRAW,
                    &mut size,
                );
            }
            let top = rc.top + (rc.bottom - rc.top - size.cy) / 2;
            let glyph = RECT {
                left: rc.left,
                top,
                right: rc.left + size.cx,
                bottom: top + size.cy,
            };
            if theme != 0 {
                DrawThemeBackground(theme, hdc, part, state, &glyph, std::ptr::null());
                CloseThemeData(theme);
            }
            let mut tr = RECT {
                left: glyph.right + scale(5, dpi),
                ..rc
            };
            DrawTextW(hdc, text.as_ptr(), len, &mut tr, flags | DT_VCENTER);
            if GetFocus() == hwnd && ui & UISF_HIDEFOCUS == 0 {
                DrawTextW(hdc, text.as_ptr(), len, &mut tr, flags | DT_CALCRECT);
                let th = tr.bottom - tr.top;
                tr.top = rc.top + (rc.bottom - rc.top - th) / 2;
                tr.bottom = tr.top + th;
                InflateRect(&mut tr, 2, 1);
                DrawFocusRect(hdc, &tr);
            }
        }
        SelectObject(hdc, old_font);
        EndPaint(hwnd, &ps);
    }
}
