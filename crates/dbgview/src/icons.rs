//! Toolbar images rendered at runtime from the Windows icon font (Segoe Fluent Icons /
//! Segoe MDL2 Assets): crisp at any DPI and zero bytes in the executable.

use std::sync::LazyLock;

use dbgview_core::win::wide;
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC,
    CreateDIBSection, CreateFontIndirectW, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, GdiFlush, LOGFONTW, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::UI::Controls::{HIMAGELIST, ILC_COLOR32, ImageList_Add, ImageList_Create};

use crate::ui::pick_face;

static FACE: LazyLock<String> =
    LazyLock::new(|| pick_face(&["Segoe Fluent Icons", "Segoe MDL2 Assets"]));

/// Image list with one `px`×`px` image per (codepoint, COLORREF).
pub fn imagelist(px: i32, glyphs: &[(u16, u32)]) -> HIMAGELIST {
    unsafe {
        let himl = ImageList_Create(px, px, ILC_COLOR32, glyphs.len() as i32, 0);
        let mut lf: LOGFONTW = std::mem::zeroed();
        lf.lfHeight = -px;
        lf.lfCharSet = DEFAULT_CHARSET;
        lf.lfQuality = ANTIALIASED_QUALITY;
        for (d, s) in lf
            .lfFaceName
            .iter_mut()
            .zip(wide(&FACE).into_iter().take(31))
        {
            *d = s;
        }
        let font = CreateFontIndirectW(&lf);
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let old_font = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00FF_FFFF);

        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: px,
            biHeight: -px, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        for &(ch, color) in glyphs {
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bmp =
                CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if bmp.is_null() {
                continue;
            }
            let old = SelectObject(dc, bmp);
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: px,
                bottom: px,
            };
            let s = [ch];
            DrawTextW(
                dc,
                s.as_ptr(),
                1,
                &mut rc,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            GdiFlush();
            // White-on-black grayscale coverage → premultiplied BGRA in the target color.
            let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (px * px) as usize);
            let (r, g, b) = (color & 0xFF, (color >> 8) & 0xFF, (color >> 16) & 0xFF);
            for p in pixels.iter_mut() {
                let a = (*p & 0xFF).max((*p >> 8) & 0xFF).max((*p >> 16) & 0xFF);
                *p = (b * a / 255) | (g * a / 255) << 8 | (r * a / 255) << 16 | a << 24;
            }
            SelectObject(dc, old);
            ImageList_Add(himl, bmp, std::ptr::null_mut());
            DeleteObject(bmp);
        }
        SelectObject(dc, old_font);
        DeleteDC(dc);
        DeleteObject(font);
        himl
    }
}
