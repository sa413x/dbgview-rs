//! dbgcat: capture debug output to stdout and/or a rotating log file.

use std::fmt::Write as _;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

use dbgview_core::capture::{CaptureError, DbwinCapture, Pid, Source};
use dbgview_core::dbgv;
use dbgview_core::filter::{FilterSet, Matcher};
use dbgview_core::ingest::{Ingest, IngestShared, LineBatch, Sink, UNKNOWN_NAME};
use dbgview_core::kdebug::VerboseKernel;
use dbgview_core::kernel::{Backend, KernelCapture};
use dbgview_core::logfile::{LogWriter, format_json};
use dbgview_core::store::LineRef;
use dbgview_core::time::{LocalClock, fmt_clock};
use dbgview_core::win::{Handle, is_elevated};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Console::{
    CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
};

const USAGE: &str = "\
dbgcat - capture OutputDebugString and kernel DbgPrint output

USAGE: dbgcat [options]
       dbgcat --extract-driver DEBUGVIEW_EXE [OUT]

  -g, --global          capture session 0 (services) too        [admin]
  -k, --kernel          capture kernel DbgPrint                  [admin]
  -v, --verbose-kernel  -k with all debug print levels enabled   [admin]
      --no-local        do not capture this logon session
  -i, --include PAT     show only matching lines
  -x, --exclude PAT     hide matching lines
  -o, --out FILE        append lines to FILE (TSV)
      --rotate-mb N     rotate FILE at N MiB (default: off)
      --keep N          rotated files to keep (default: 5)
      --json            JSON lines on stdout
  -q, --quiet           nothing on stdout (use with --out)
      --merge           join unterminated fragments of senders that use \\n
      --no-color        plain stdout even on a console
      --extract-driver  copy the kernel driver out of Sysinternals DebugView
                        (OUT defaults to dbgv-rs.sys next to dbgcat.exe)
  -h, --help

Patterns: ';'-separated, case-insensitive substrings with * and ? wildcards,
/regex/ for regular expressions. Lines match on message text or process name.
";

struct Args {
    local: bool,
    global: bool,
    kernel: bool,
    verbose: bool,
    include: String,
    exclude: String,
    out: Option<PathBuf>,
    rotate_mb: u64,
    keep: u32,
    json: bool,
    quiet: bool,
    merge: bool,
    color: bool,
}

/// `dbgcat --extract-driver EXE [OUT]`.
fn extract_driver(mut rest: impl Iterator<Item = String>) -> ExitCode {
    let Some(exe) = rest.next() else {
        eprintln!("dbgcat: --extract-driver needs the path of Dbgview.exe or dbgview64.exe");
        return ExitCode::from(2);
    };
    let beside = std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join(dbgv::DRIVER_FILE)));
    let Some(out) = rest.next().map(PathBuf::from).or(beside) else {
        eprintln!("dbgcat: cannot locate dbgcat.exe; give the output path");
        return ExitCode::from(2);
    };
    let image = match dbgv::extract_driver(exe.as_ref()) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("dbgcat: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = std::fs::write(&out, &image) {
        eprintln!("dbgcat: {}: {e}", out.display());
        return ExitCode::FAILURE;
    }
    println!(
        "dbgcat: wrote {} ({} bytes)\n\nKeep it next to dbgview.exe / dbgcat.exe: kernel capture installs it \
         as a temporary service while it runs and removes it afterwards.",
        out.display(),
        image.len(),
    );
    ExitCode::SUCCESS
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        local: true,
        global: false,
        kernel: false,
        verbose: false,
        include: String::new(),
        exclude: String::new(),
        out: None,
        rotate_mb: 0,
        keep: 5,
        json: false,
        quiet: false,
        merge: false,
        color: true,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-g" | "--global" => a.global = true,
            "-k" | "--kernel" => a.kernel = true,
            "-v" | "--verbose-kernel" => {
                a.verbose = true;
                a.kernel = true;
            }
            "--no-local" => a.local = false,
            "-i" | "--include" => a.include = value(&arg)?,
            "-x" | "--exclude" => a.exclude = value(&arg)?,
            "-o" | "--out" => a.out = Some(value(&arg)?.into()),
            "--rotate-mb" => {
                a.rotate_mb = value(&arg)?
                    .parse()
                    .map_err(|_| "--rotate-mb: not a number")?
            }
            "--keep" => a.keep = value(&arg)?.parse().map_err(|_| "--keep: not a number")?,
            "--json" => a.json = true,
            "-q" | "--quiet" => a.quiet = true,
            "--merge" => a.merge = true,
            "--no-color" => a.color = false,
            "-h" | "--help" | "/?" => return Err(String::new()),
            other => return Err(format!("unknown option: {other}")),
        }
    }
    if !(a.local || a.global || a.kernel) {
        return Err("nothing to capture".into());
    }
    if a.quiet && a.out.is_none() {
        return Err("--quiet without --out discards everything".into());
    }
    Ok(a)
}

/// Signaled by Ctrl+C or when stdout goes away.
static STOP: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
/// Signaled once the sources are released (driver service removed) and output flushed.
static DONE: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());

fn request_stop() {
    let h = STOP.load(Ordering::Acquire);
    if !h.is_null() {
        unsafe { SetEvent(h as HANDLE) };
    }
}

unsafe extern "system" fn on_ctrl(kind: u32) -> i32 {
    request_stop();
    // Closing the console, logoff and shutdown end the process when the handler
    // returns: give main a moment to clean up (the system allows about 5 s).
    if kind == CTRL_CLOSE_EVENT || kind == CTRL_LOGOFF_EVENT || kind == CTRL_SHUTDOWN_EVENT {
        let done = DONE.load(Ordering::Acquire);
        if !done.is_null() {
            unsafe { WaitForSingleObject(done as HANDLE, 4500) };
        }
    }
    1
}

struct CliSink {
    names: Vec<Box<str>>,
    filter: FilterSet,
    clock: LocalClock,
    json: bool,
    quiet: bool,
    color: bool,
    log: Option<LogWriter>,
    buf: String,
    seq: u64,
    failed: bool,
}

impl Sink for CliSink {
    fn push(&mut self, b: &LineBatch) {
        self.names.extend(b.new_names.iter().cloned());
        self.buf.clear();
        for m in &b.lines {
            let process = &self.names[m.proc as usize];
            let text = b.line(m);
            if !self.filter.passes(process, text) {
                continue;
            }
            if let Some(log) = &mut self.log {
                log.write(m.time, m.pid, process, m.src, text);
            }
            if self.quiet {
                continue;
            }
            if self.json {
                let rec = LineRef {
                    seq: self.seq,
                    time: m.time,
                    pid: m.pid,
                    process,
                    src: m.src,
                    text,
                };
                format_json(&mut self.buf, &self.clock, &rec);
            } else {
                let (dim, reset) = if self.color {
                    ("\x1b[90m", "\x1b[0m")
                } else {
                    ("", "")
                };
                let kernel = if m.src == Source::Kernel { "K " } else { "" };
                self.buf.push_str(dim);
                fmt_clock(&mut self.buf, self.clock.to_local(m.time), true);
                let _ = write!(self.buf, " {:>6} {kernel}{process}{reset}  ", Pid(m.pid));
                self.buf.push_str(text);
                self.buf.push('\n');
            }
            self.seq += 1;
        }
        if !self.buf.is_empty()
            && !self.failed
            && std::io::stdout()
                .lock()
                .write_all(self.buf.as_bytes())
                .is_err()
        {
            // Broken pipe (`dbgcat | head`): stop capturing.
            self.failed = true;
            request_stop();
        }
    }

    fn idle(&mut self) {
        if let Some(log) = &mut self.log {
            log.flush();
            if let Some(e) = log.error.take() {
                eprintln!("dbgcat: log file: {e}");
                self.log = None;
            }
        }
    }
}

fn console_supports_vt() -> bool {
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        let mut mode = 0;
        GetConsoleMode(out, &mut mode) != 0
            && SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

fn main() -> ExitCode {
    if let Some(code) = dbgv::guard_entry() {
        return ExitCode::from(code as u8);
    }
    let mut argv = std::env::args().skip(1);
    if argv.next().as_deref() == Some("--extract-driver") {
        return extract_driver(argv);
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) if e.is_empty() => {
            println!("{USAGE}\nKernel driver:\n{}", dbgv::setup_help());
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("dbgcat: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let compile =
        |what: &str, spec: &str| Matcher::compile(spec).map_err(|e| format!("{what}: {e}"));
    let filter = match (
        compile("--include", &args.include),
        compile("--exclude", &args.exclude),
    ) {
        (Ok(include), Ok(exclude)) => FilterSet {
            include,
            exclude,
            highlights: Vec::new(),
        },
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("dbgcat: {e}");
            return ExitCode::from(2);
        }
    };
    let log = match &args.out {
        Some(path) => match LogWriter::open(path, true, args.rotate_mb * 1024 * 1024, args.keep) {
            Ok(w) => Some(w),
            Err(e) => {
                eprintln!("dbgcat: {}: {e}", path.display());
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let stop = Handle::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
        .expect("CreateEvent");
    STOP.store(stop.raw(), Ordering::Release);
    let done = Handle::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
        .expect("CreateEvent");
    DONE.store(done.raw(), Ordering::Release);
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1) };

    let shared = Arc::new(IngestShared::default());
    shared.merge_partial.store(args.merge, Ordering::Relaxed);
    let kernel_shared = shared.clone();
    let sink = CliSink {
        names: vec![UNKNOWN_NAME.into()],
        filter,
        clock: LocalClock::new(),
        json: args.json,
        quiet: args.quiet,
        color: args.color && !args.json && console_supports_vt(),
        log,
        buf: String::new(),
        seq: 0,
        failed: false,
    };
    let ingest = Ingest::spawn(sink, shared);

    let admin_hint = if is_elevated() {
        ""
    } else {
        " (run from an elevated prompt)"
    };
    let mut started = Vec::new();
    let mut local = None;
    let mut global = None;
    let mut kernel = None;
    let mut verbose = None;
    if args.local {
        match DbwinCapture::start(Source::Local, ingest.sender()) {
            Ok(c) => {
                local = Some(c);
                started.push("local");
            }
            Err(e) => eprintln!("dbgcat: local capture: {e}"),
        }
    }
    if args.global {
        match DbwinCapture::start(Source::Global, ingest.sender()) {
            Ok(c) => {
                global = Some(c);
                started.push("global");
            }
            Err(e) => eprintln!("dbgcat: global capture: {e}{admin_hint}"),
        }
    }
    if args.kernel {
        match KernelCapture::start(ingest.sender(), kernel_shared) {
            Ok(c) => {
                match (c.backend(), c.driver_error()) {
                    (Backend::Driver, _) => started.push("kernel (driver)"),
                    (Backend::Etw, Some(CaptureError::DriverMissing)) => {
                        started.push("kernel (ETW)");
                        eprintln!(
                            "dbgcat: kernel: the DebugView driver is not installed, using ETW \
                             (see dbgcat --help)"
                        );
                    }
                    (Backend::Etw, e) => {
                        started.push("kernel (ETW)");
                        if let Some(e) = e {
                            eprintln!(
                                "dbgcat: kernel: DebugView driver unavailable ({e}), using ETW"
                            );
                        }
                    }
                }
                kernel = Some(c);
            }
            Err(e) => eprintln!("dbgcat: kernel capture: {e}{admin_hint}"),
        }
    }
    // The levels are system-wide: leave them alone when nothing captures the output.
    if args.verbose && kernel.is_some() {
        match VerboseKernel::enable() {
            Ok(v) => verbose = Some(v),
            Err(e) => eprintln!("dbgcat: verbose kernel output: {e}"),
        }
    }
    if started.is_empty() {
        return ExitCode::FAILURE;
    }
    eprintln!("dbgcat: capturing {} (Ctrl+C to stop)", started.join(", "));

    unsafe { WaitForSingleObject(stop.raw(), INFINITE) };

    // Release the sources first so senders stop waiting, then drain the pipeline.
    drop((local, global, kernel, verbose));
    drop(ingest);
    unsafe { SetEvent(done.raw()) };
    ExitCode::SUCCESS
}
