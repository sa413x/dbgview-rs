//! Generates the Win32 resources (manifest, icon from `res/dbgview.ico`, version info)
//! as a binary `.res` file and hands it to the linker. No rc.exe or extra crates needed.

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const RT_MANIFEST: u16 = 24;
const LANG_EN_US: u16 = 0x0409;

/// `{VERSION}` is replaced with the package version.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="dbgview-rs" version="{VERSION}"/>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
</assembly>
"#;

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn u16s(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn u32s(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn wstr(buf: &mut Vec<u8>, s: &str) {
    for c in s.encode_utf16().chain(Some(0)) {
        u16s(buf, c);
    }
}

/// One resource entry with ordinal type and name.
fn resource(res: &mut Vec<u8>, ty: u16, name: u16, lang: u16, data: &[u8]) {
    u32s(res, data.len() as u32);
    u32s(res, 32); // header size
    u16s(res, 0xFFFF);
    u16s(res, ty);
    u16s(res, 0xFFFF);
    u16s(res, name);
    u32s(res, 0); // data version
    u16s(res, 0x1030); // moveable | pure | discardable
    u16s(res, lang);
    u32s(res, 0); // version
    u32s(res, 0); // characteristics
    res.extend_from_slice(data);
    pad4(res);
}

// ---- icon -------------------------------------------------------------------------

/// Adds every image of an `.ico` file as RT_ICON (ids 1..) plus the RT_GROUP_ICON 1
/// directory pointing at them. The images (BMP or PNG) are copied as they are.
fn icon_resources(res: &mut Vec<u8>, ico: &[u8]) {
    let u16_at = |o: usize| u16::from_le_bytes([ico[o], ico[o + 1]]);
    let u32_at = |o: usize| u32::from_le_bytes(ico[o..o + 4].try_into().unwrap());
    assert!(
        ico.len() >= 6 && u16_at(2) == 1,
        "res/dbgview.ico is not an icon file"
    );
    let count = u16_at(4);
    let mut group = Vec::new();
    u16s(&mut group, 0);
    u16s(&mut group, 1);
    u16s(&mut group, count);
    for i in 0..count {
        // ICONDIRENTRY: w h colors reserved planes:u16 bpp:u16 size:u32 offset:u32
        let e = 6 + 16 * i as usize;
        let (size, offset) = (u32_at(e + 8) as usize, u32_at(e + 12) as usize);
        let id = i + 1;
        resource(res, RT_ICON, id, LANG_EN_US, &ico[offset..offset + size]);
        // GRPICONDIRENTRY: the same 12 leading bytes, then the resource id.
        group.extend_from_slice(&ico[e..e + 12]);
        u16s(&mut group, id);
    }
    resource(res, RT_GROUP_ICON, 1, LANG_EN_US, &group);
}

// ---- version ------------------------------------------------------------------------

enum Value<'a> {
    None,
    Binary(&'a [u8]),
    Text(&'a str),
}

fn version_node(buf: &mut Vec<u8>, key: &str, value: Value, children: &dyn Fn(&mut Vec<u8>)) {
    pad4(buf);
    let start = buf.len();
    u16s(buf, 0); // wLength, patched below
    let (vlen, ty) = match &value {
        Value::None => (0, 1),
        Value::Binary(b) => (b.len() as u16, 0),
        Value::Text(t) => (t.encode_utf16().count() as u16 + 1, 1),
    };
    u16s(buf, vlen);
    u16s(buf, ty);
    wstr(buf, key);
    pad4(buf);
    match value {
        Value::None => {}
        Value::Binary(b) => buf.extend_from_slice(b),
        Value::Text(t) => wstr(buf, t),
    }
    children(buf);
    let len = (buf.len() - start) as u16;
    buf[start..start + 2].copy_from_slice(&len.to_le_bytes());
}

/// Major, minor and patch of the package version.
fn version_numbers() -> [u32; 3] {
    ["MAJOR", "MINOR", "PATCH"].map(|part| {
        let v = env::var(format!("CARGO_PKG_VERSION_{part}")).unwrap();
        v.parse().unwrap()
    })
}

fn version_info() -> Vec<u8> {
    let ver = env::var("CARGO_PKG_VERSION").unwrap();
    let [ma, mi, pa] = version_numbers();
    let mut fixed = Vec::new();
    for v in [
        0xFEEF_04BD,
        0x0001_0000,
        ma << 16 | mi,
        pa << 16,
        ma << 16 | mi,
        pa << 16,
        0x3F,
        0,
        0x0004_0004,
        1,
        0,
        0,
        0,
    ] {
        u32s(&mut fixed, v);
    }
    let desc = env::var("CARGO_PKG_DESCRIPTION").unwrap();
    let strings: Vec<(&str, String)> = vec![
        ("FileDescription", "DebugView-rs".to_owned()),
        ("FileVersion", ver.clone()),
        ("InternalName", "dbgview".to_owned()),
        ("OriginalFilename", "dbgview.exe".to_owned()),
        ("ProductName", "DebugView-rs".to_owned()),
        ("ProductVersion", ver.clone()),
        ("Comments", desc),
    ];
    let mut buf = Vec::new();
    version_node(&mut buf, "VS_VERSION_INFO", Value::Binary(&fixed), &|b| {
        version_node(b, "StringFileInfo", Value::None, &|b| {
            version_node(b, "040904B0", Value::None, &|b| {
                for (k, v) in &strings {
                    version_node(b, k, Value::Text(v), &|_| {});
                }
            });
        });
        version_node(b, "VarFileInfo", Value::None, &|b| {
            version_node(
                b,
                "Translation",
                Value::Binary(&[0x09, 0x04, 0xB0, 0x04]),
                &|_| {},
            );
        });
    });
    buf
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=res/dbgview.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }
    let mut res = Vec::new();
    resource(&mut res, 0, 0, 0, &[]); // the empty leading entry every .res starts with
    let [ma, mi, pa] = version_numbers();
    let manifest = MANIFEST.replace("{VERSION}", &format!("{ma}.{mi}.{pa}.0"));
    resource(&mut res, RT_MANIFEST, 1, LANG_EN_US, manifest.as_bytes());

    let ico = fs::read("res/dbgview.ico").expect("read res/dbgview.ico");
    icon_resources(&mut res, &ico);
    resource(&mut res, RT_VERSION, 1, LANG_EN_US, &version_info());

    let out = PathBuf::from(env::var("OUT_DIR").unwrap()).join("dbgview.res");
    fs::write(&out, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
