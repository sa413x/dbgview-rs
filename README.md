<div align="center">

<img src="assets/logo.svg" alt="dbgview-rs logo" width="112" height="112" />

# dbgview-rs

**Native Win32 viewer for `OutputDebugString` and kernel `DbgPrint`, laid out like Sysinternals DebugView.**

<p>
  <img src="https://img.shields.io/badge/platform-Windows%20(x64%20%7C%20x86%20%7C%20ARM64)-0078D6?style=flat-square&logo=windows&logoColor=white" alt="Platform: Windows" />
  <img src="https://img.shields.io/badge/rust-1.88%2B%20(edition%202024)-CE422B?style=flat-square&logo=rust&logoColor=white" alt="Rust 1.88+" />
  <img src="https://img.shields.io/badge/deps-2%20crates-2E8B57?style=flat-square" alt="Dependencies: 2 crates" />
  <img src="https://img.shields.io/badge/license-MIT-4B5563?style=flat-square" alt="License: MIT" />
  <img src="https://img.shields.io/badge/craftsmanship-certified%20slop-D97706?style=flat-square" alt="Certified Slop" />
</p>

*Full disclosure: this is an unapologetically slopped project — prompted into existence until it actually worked, somehow survived without Electron or a GUI framework, and ended up as a standalone native Win32 executable with two crates in `Cargo.toml`.*

</div>

---

## What's in the box

`dbgview-rs` is a small Rust workspace providing a GUI viewer, a CLI capture tool, and a sender-side load generator:

| Binary / Crate | Purpose |
| --- | --- |
| `dbgview.exe` | Native Win32 dark-mode GUI (`LVS_OWNERDATA` virtual list, Per-Monitor V2 DPI, static CRT). |
| `dbgcat.exe` | Console capture to stdout (ANSI color or JSON lines), rotating TSV log files, and driver extractor. |
| `dbgspam.exe` | Load generator & sender-side latency benchmark for `OutputDebugStringA/W` and `ntdll!DbgPrintEx`. |
| `dbgview-core` | Shared capture engine, ingest pipeline, filter compiler, arena store, and log reader/writer. |

## Highlights

- **Win32 & Kernel capture** — local logon session `OutputDebugString`, Global/Session 0 Win32 (services), and kernel `DbgPrint`/`DbgPrintEx` via either the Sysinternals DebugView driver or a private ETW system logger session, plus verbose kernel filter level toggling.
- **Minimal sender overhead** — the DBWIN reader thread only copies out of the 4 KiB shared buffer and hands it back immediately. UTF-8 / system ACP decoding, line splitting/merging, process resolution, and storage run on the ingest thread.
- **Filtering & highlighting** — `;`-separated case-insensitive substrings with `*` / `?` wildcards and `/regex/` terms, matching against message text or process name. Six customizable highlight slots and right-click quick include/exclude/highlight by process.
- **Bounded memory & logging** — chunked in-memory arena with a configurable MiB budget (oldest-first eviction), live logging to TSV with optional size-based rotation (*File → Log Rotation*, `--rotate-mb`), and log file open/save (also reads classic Sysinternals DebugView `.log` files).
- **Tiny native footprint** — only `windows-sys` and `regex` as external dependencies. Built with `+crt-static`, fat LTO, and stripped symbols, so each `.exe` runs standalone without `vcruntime140.dll`.

## Building from source

### Requirements

- **Target:** Windows 10 / 11 (`x86_64`, `i686`, or `aarch64` MSVC)
- **Toolchain:** Rust `1.88+` (Edition 2024)
  - On Windows: Visual Studio C++ Build Tools (MSVC linker).
  - On Linux / macOS: [`cargo-xwin`](https://github.com/rust-cross/cargo-xwin) + `lld` (see below).
  - No `rc.exe` is needed — `crates/dbgview/build.rs` writes the Win32 manifest, icon, and version info `.res` binary directly in Rust.

### Build (Windows)

```powershell
cargo build --release
```

Static CRT linking is already configured in [`.cargo/config.toml`](.cargo/config.toml). Release binaries land in `target\release\`:

- `target\release\dbgview.exe`
- `target\release\dbgcat.exe`
- `target\release\dbgspam.exe`

### Cross-compiling from Linux / macOS

Because there are no C/C++ build dependencies and `build.rs` emits `.res` without `rc.exe`, you can cross-compile Windows MSVC binaries directly from Linux or macOS using [`cargo-xwin`](https://github.com/rust-cross/cargo-xwin):

```bash
rustup target add x86_64-pc-windows-msvc
cargo install cargo-xwin
cargo xwin build --release --target x86_64-pc-windows-msvc
```

Binaries land in `target/x86_64-pc-windows-msvc/release/` (same works for `aarch64-pc-windows-msvc` and `i686-pc-windows-msvc`).

> Note: `*-pc-windows-gnu` (MinGW) is not recommended — `crates/dbgview/build.rs` only embeds the `.res` file (app icon, version info, ComCtl32 v6 & Per-Monitor V2 DPI manifest) on `msvc` targets.

### Tests

```powershell
cargo test
```

> Note: the end-to-end DBWIN test in `dbgview-core` skips itself automatically if another DBWIN reader (such as DebugView or `dbgview.exe`) is already running in the current session.

## Usage

### GUI (`dbgview.exe`)

Launch `dbgview.exe` directly or pass DebugView-style switches (`/` or `-` prefix):

```powershell
dbgview.exe /k /g /l C:\logs\capture.log
```

| Switch | Effect |
| --- | --- |
| `/k` | Enable kernel capture on startup *(admin)* |
| `/g` | Enable Global Win32 (Session 0) capture on startup *(admin)* |
| `/v` | Enable verbose kernel output *(admin, implies `/k`)* |
| `/l <file>` | Start logging to `<file>` immediately; appends, and rotates as set in *File → Log Rotation* |

Settings (window placement, columns, font, filters, highlight colors, memory limit, rotation) are saved to `%APPDATA%\dbgview-rs\dbgview.ini`.

<details>
<summary>Keyboard shortcuts</summary>

| Shortcut | Action |
| --- | --- |
| `Ctrl+E` | Toggle capture |
| `Ctrl+W` | Toggle Win32 capture |
| `Ctrl+K` | Toggle kernel capture |
| `Ctrl+A` | Toggle autoscroll |
| `Ctrl+X` | Clear display |
| `Ctrl+L` | Filter / Highlight dialog |
| `Ctrl+H` | History memory limit |
| `Ctrl+T` | Toggle clock vs. elapsed time |
| `Ctrl+F` / `F3` / `Shift+F3` | Find / Next / Previous |
| `Ctrl+O` / `Ctrl+S` | Open / Save log |
| `Ctrl+C` | Copy selected lines |

</details>

### CLI (`dbgcat.exe`)

```powershell
# Capture local OutputDebugString to stdout
dbgcat

# Capture local + Session 0 + kernel as JSON lines (run as Administrator)
dbgcat -g -k --json

# Filter by process or regex and write to a rotating TSV log silently
dbgcat -i "myapp.exe; /error|fatal/" -x "heartbeat" -o app.log --rotate-mb 50 --keep 5 -q
```

Run `dbgcat --help` for the full option list.

### Load generator / demo (`dbgspam.exe`)

```powershell
# Emit a handful of sample lines (ASCII, UTF-8, UTF-16, fragments, long lines, tabs)
dbgspam --demo

# Benchmark sender-side OutputDebugString latency (100k messages across 2 threads)
dbgspam -n 100000 -t 2
```

## Kernel capture

Kernel capture (`Ctrl+K` in `dbgview`, `-k` in `dbgcat`) requires administrator privileges. It uses the Sysinternals DebugView driver (`dbgv.sys`) when `dbgv-rs.sys` sits next to the executable, and falls back to a private ETW session otherwise. The GUI status bar shows which backend is active: `Kernel (driver)` or `Kernel (ETW)`. The 32-bit build running on 64-bit Windows always uses ETW; use the build matching your Windows for the driver.

| | DebugView driver (`dbgv-rs.sys`) | ETW session |
| --- | --- | --- |
| Setup | Extract driver next to the `.exe` once | None |
| Process ID & name on kernel lines | No | Yes |
| Tabs in messages | Converted to spaces | Preserved |

### Extracting the driver

`dbgview-rs` does **not** bundle or redistribute the Sysinternals driver. If you want the driver backend, extract it once from your own copy of Sysinternals DebugView:

1. Download DebugView from Microsoft: <https://learn.microsoft.com/sysinternals/downloads/debugview>
2. Run:
   ```powershell
   dbgcat --extract-driver C:\path\to\dbgview64.exe
   ```
   This picks the driver matching your machine's architecture (`Dbgview.exe` works too) and writes `dbgv-rs.sys` next to `dbgcat.exe`. Keep `dbgv-rs.sys` next to `dbgview.exe` / `dbgcat.exe`.

### Service lifecycle & cleanup

Nothing is installed permanently:

- On start, the driver image is verified (only a validly signed Sysinternals DebugView driver is accepted), copied into `System32\drivers`, and loaded as the temporary service `dbgv-rs`.
- Stopping capture or closing the program unloads the driver and deletes both the service and the file copy.
- If the process crashes or is forcefully terminated, a small guard process spawned at capture start performs the same cleanup.
- If even the guard cannot run (e.g., sudden power loss), the service is already marked for deletion and Windows cleans it up on next boot.

Only one consumer can hold the driver open at a time, so Sysinternals DebugView cannot capture kernel output while `dbgview-rs` is using the driver (and vice versa).

## License

[MIT](LICENSE)

Not affiliated with or endorsed by Microsoft. Sysinternals and DebugView are trademarks of Microsoft Corporation.
