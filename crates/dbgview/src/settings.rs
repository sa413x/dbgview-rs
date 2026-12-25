//! Persistent settings: `%APPDATA%\dbgview-rs\dbgview.ini` (`key=value` lines).

use std::fmt::Write as _;
use std::path::PathBuf;

pub const HIGHLIGHTS: usize = 6;
pub const COLUMNS: usize = 5;

/// Default highlight backgrounds (COLORREF), muted for the dark list.
pub const PALETTE: [u32; HIGHLIGHTS] = [
    rgb(0x5C, 0x4B, 0x14), // amber
    rgb(0x6B, 0x25, 0x25), // red
    rgb(0x25, 0x57, 0x2D), // green
    rgb(0x21, 0x46, 0x78), // blue
    rgb(0x4D, 0x31, 0x75), // violet
    rgb(0x6E, 0x3D, 0x18), // orange
];

/// Defaults of the former light theme: saved settings holding them get [`PALETTE`].
const LIGHT_PALETTE: [u32; HIGHLIGHTS] = [
    rgb(0xFF, 0xE7, 0x9A),
    rgb(0xFF, 0xC4, 0xC4),
    rgb(0xC6, 0xEB, 0xC6),
    rgb(0xC4, 0xDD, 0xFF),
    rgb(0xE6, 0xD2, 0xFA),
    rgb(0xFF, 0xD9, 0xB8),
];

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

/// A capture option of the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapOption {
    Local,
    Global,
    Kernel,
    Verbose,
}

/// Capture options that failed to start. They are off for now, but [`Settings`] keeps what
/// the user chose: that is what gets saved and handed to an elevated instance.
#[derive(Clone, Copy, Debug, Default)]
pub struct Failed(u8);

impl Failed {
    pub fn insert(&mut self, o: CapOption) {
        self.0 |= 1 << o as u8;
    }

    /// Forgets the failure of `o` so that it is tried again. Verbose output needs kernel
    /// capture, so these two go together.
    pub fn retry(&mut self, o: CapOption) {
        let bits = match o {
            CapOption::Kernel | CapOption::Verbose => {
                1 << CapOption::Kernel as u8 | 1 << CapOption::Verbose as u8
            }
            o => 1 << o as u8,
        };
        self.0 &= !bits;
    }

    fn contains(self, o: CapOption) -> bool {
        self.0 & 1 << o as u8 != 0
    }
}

#[derive(Clone, Debug)]
pub struct Settings {
    /// Normal window rect (workspace coordinates) and maximized flag.
    pub placement: Option<([i32; 4], bool)>,
    /// Column widths at 96 DPI.
    pub columns: [i32; COLUMNS],
    pub font_face: String,
    pub font_pt: i32,
    pub autoscroll: bool,
    pub clock: bool,
    pub millis: bool,
    pub on_top: bool,
    pub capture: bool,
    pub cap_local: bool,
    pub cap_global: bool,
    pub cap_kernel: bool,
    pub verbose: bool,
    pub merge: bool,
    pub limit_mb: u32,
    pub log_rotate_mb: u32,
    pub log_keep: u32,
    pub include: String,
    pub exclude: String,
    pub highlights: [(String, u32); HIGHLIGHTS],
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            placement: None,
            columns: [64, 96, 56, 120, 1400],
            font_face: String::new(),
            font_pt: 9,
            autoscroll: true,
            clock: true,
            millis: true,
            on_top: false,
            capture: true,
            cap_local: true,
            cap_global: false,
            cap_kernel: false,
            verbose: false,
            merge: false,
            limit_mb: 1024,
            log_rotate_mb: 0,
            log_keep: 5,
            include: String::new(),
            exclude: String::new(),
            highlights: std::array::from_fn(|i| (String::new(), PALETTE[i])),
        }
    }
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")?;
    Some(PathBuf::from(base).join("dbgview-rs").join("dbgview.ini"))
}

fn flag(v: &str) -> bool {
    v == "1" || v.eq_ignore_ascii_case("true")
}

impl Settings {
    /// Records the user's choice for a capture option.
    pub fn set(&mut self, o: CapOption, on: bool) {
        match o {
            CapOption::Local => self.cap_local = on,
            CapOption::Global => self.cap_global = on,
            // Verbose output is a kernel capture option: it goes off with kernel capture
            // and turns it on.
            CapOption::Kernel => {
                self.cap_kernel = on;
                self.verbose &= on;
            }
            CapOption::Verbose => {
                self.verbose = on;
                self.cap_kernel |= on;
            }
        }
    }

    /// True when the user chose `o` and it did not fail to start.
    pub fn enabled(&self, o: CapOption, failed: Failed) -> bool {
        !failed.contains(o)
            && match o {
                CapOption::Local => self.cap_local,
                CapOption::Global => self.cap_global,
                CapOption::Kernel => self.cap_kernel,
                CapOption::Verbose => self.verbose && self.enabled(CapOption::Kernel, failed),
            }
    }

    pub fn load() -> Settings {
        let mut s = Settings::default();
        let Some(text) = path().and_then(|p| std::fs::read_to_string(p).ok()) else {
            return s;
        };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let n = || v.trim().parse::<i64>().ok();
            match k.trim() {
                "placement" => {
                    let p: Vec<i32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    if p.len() == 5 && p[2] > p[0] && p[3] > p[1] {
                        s.placement = Some(([p[0], p[1], p[2], p[3]], p[4] != 0));
                    }
                }
                "columns" => {
                    let c: Vec<i32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                    if c.len() == COLUMNS {
                        for (dst, w) in s.columns.iter_mut().zip(c) {
                            *dst = w.clamp(16, 10_000);
                        }
                    }
                }
                "font_face" => s.font_face = v.trim().to_owned(),
                "font_pt" => s.font_pt = n().map_or(9, |x| x.clamp(6, 48) as i32),
                "autoscroll" => s.autoscroll = flag(v),
                "clock" => s.clock = flag(v),
                "millis" => s.millis = flag(v),
                "on_top" => s.on_top = flag(v),
                "capture" => s.capture = flag(v),
                "cap_local" => s.cap_local = flag(v),
                "cap_global" => s.cap_global = flag(v),
                "cap_kernel" => s.cap_kernel = flag(v),
                "verbose" => s.verbose = flag(v),
                "merge" => s.merge = flag(v),
                "limit_mb" => s.limit_mb = n().map_or(1024, |x| x.clamp(16, 1 << 20) as u32),
                "log_rotate_mb" => s.log_rotate_mb = n().map_or(0, |x| x.clamp(0, 1 << 20) as u32),
                "log_keep" => s.log_keep = n().map_or(5, |x| x.clamp(1, 1000) as u32),
                "include" => s.include = v.to_owned(),
                "exclude" => s.exclude = v.to_owned(),
                k => {
                    if let Some(i) = k
                        .strip_prefix("hl")
                        .and_then(|i| i.parse::<usize>().ok())
                        .filter(|&i| i < HIGHLIGHTS)
                    {
                        s.highlights[i].0 = v.to_owned();
                    } else if let Some(i) = k
                        .strip_prefix("hlcolor")
                        .and_then(|i| i.parse::<usize>().ok())
                        .filter(|&i| i < HIGHLIGHTS)
                        && let Ok(c) = u32::from_str_radix(v.trim().trim_start_matches('#'), 16)
                    {
                        // Stored as #RRGGBB.
                        let c = rgb((c >> 16) as u8, (c >> 8) as u8, c as u8);
                        s.highlights[i].1 = if c == LIGHT_PALETTE[i] { PALETTE[i] } else { c };
                    }
                }
            }
        }
        s.cap_kernel |= s.verbose;
        s
    }

    pub fn save(&self) {
        let Some(path) = path() else { return };
        let mut o = String::new();
        let b = |x: bool| if x { 1 } else { 0 };
        if let Some((r, max)) = self.placement {
            let _ = writeln!(
                o,
                "placement={},{},{},{},{}",
                r[0],
                r[1],
                r[2],
                r[3],
                b(max)
            );
        }
        let cols: Vec<String> = self.columns.iter().map(i32::to_string).collect();
        let _ = writeln!(o, "columns={}", cols.join(","));
        let _ = writeln!(o, "font_face={}", self.font_face);
        let _ = writeln!(o, "font_pt={}", self.font_pt);
        for (k, v) in [
            ("autoscroll", self.autoscroll),
            ("clock", self.clock),
            ("millis", self.millis),
            ("on_top", self.on_top),
            ("capture", self.capture),
            ("cap_local", self.cap_local),
            ("cap_global", self.cap_global),
            ("cap_kernel", self.cap_kernel),
            ("verbose", self.verbose),
            ("merge", self.merge),
        ] {
            let _ = writeln!(o, "{k}={}", b(v));
        }
        let _ = writeln!(o, "limit_mb={}", self.limit_mb);
        let _ = writeln!(o, "log_rotate_mb={}", self.log_rotate_mb);
        let _ = writeln!(o, "log_keep={}", self.log_keep);
        let _ = writeln!(o, "include={}", self.include);
        let _ = writeln!(o, "exclude={}", self.exclude);
        for (i, (pat, c)) in self.highlights.iter().enumerate() {
            let _ = writeln!(o, "hl{i}={pat}");
            let _ = writeln!(
                o,
                "hlcolor{i}=#{:02X}{:02X}{:02X}",
                c & 0xFF,
                (c >> 8) & 0xFF,
                (c >> 16) & 0xFF
            );
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, o);
    }
}
