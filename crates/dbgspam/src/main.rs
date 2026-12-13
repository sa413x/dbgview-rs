//! dbgspam: emit debug output and measure what the reader costs the sender.
//!
//! Every `OutputDebugString` call blocks until the reader hands the DBWIN buffer back,
//! so per-call latency on the sender side is the number that matters.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use dbgview_core::win::ntdll_proc;
use windows_sys::Win32::System::Diagnostics::Debug::{OutputDebugStringA, OutputDebugStringW};

const USAGE: &str = "\
dbgspam - debug output load generator / latency benchmark

USAGE: dbgspam [options]

  -n N          messages per thread (default 100000)
  -t N          threads (default 1)
  -s N          message size in bytes (default 64)
  --wide        use OutputDebugStringW
  --newline     terminate messages with \\n
  --dbgprint    use ntdll!DbgPrintEx (captured by kernel capture)
  --demo        send a short set of sample messages (unicode, fragments, long lines)
  --rate N      throttle to about N messages/s per thread
  -h, --help";

#[derive(Clone)]
struct Opts {
    count: usize,
    threads: usize,
    size: usize,
    wide: bool,
    newline: bool,
    dbgprint: bool,
    rate: u64,
}

type DbgPrintEx = unsafe extern "C" fn(u32, u32, *const u8, ...) -> u32;
const DPFLTR_IHVDRIVER_ID: u32 = 77;
const DPFLTR_ERROR_LEVEL: u32 = 0;

fn dbgprint() -> DbgPrintEx {
    let p = ntdll_proc(b"DbgPrintEx\0").expect("ntdll!DbgPrintEx");
    unsafe { std::mem::transmute::<*const c_void, DbgPrintEx>(p) }
}

fn emit(o: &Opts, text: &str, dp: Option<DbgPrintEx>) {
    if let Some(dp) = dp {
        let z = format!("{text}\0");
        unsafe {
            dp(
                DPFLTR_IHVDRIVER_ID,
                DPFLTR_ERROR_LEVEL,
                c"%s".as_ptr().cast(),
                z.as_ptr(),
            )
        };
    } else if o.wide {
        let z: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        unsafe { OutputDebugStringW(z.as_ptr()) };
    } else {
        let z = format!("{text}\0");
        unsafe { OutputDebugStringA(z.as_ptr()) };
    }
}

fn demo(o: &Opts) {
    let dp = o.dbgprint.then(dbgprint);
    let send = |s: &str| emit(o, s, dp);
    send("dbgspam demo: plain ASCII line");
    send("dbgspam demo: two lines in one call\nsecond line\n");
    let wide = Opts {
        wide: true,
        ..o.clone()
    };
    emit(
        &wide,
        "dbgspam demo: OutputDebugStringW — Привет, мир! ü ñ 中文\n",
        None,
    );
    // UTF-8 bytes through the ANSI API, as a UTF-8-ACP process would send them.
    emit(
        &Opts {
            wide: false,
            ..o.clone()
        },
        "dbgspam demo: UTF-8 через A-API — 🦀\n",
        None,
    );
    send("dbgspam demo: fragment one + ");
    send("fragment two\n");
    send(&format!(
        "dbgspam demo: long line {}\n",
        "0123456789".repeat(1000)
    ));
    send("dbgspam demo:\ttabs\tare\texpanded");
    for i in 0..10 {
        send(&format!(
            "dbgspam demo: [info] item {i} processed in {} ms\n",
            i * 7 % 13
        ));
    }
    send("dbgspam demo: [error] something failed: ERROR_ACCESS_DENIED\n");
    send("dbgspam demo: [warn] retrying\n");
}

fn worker(o: Opts, t: usize) -> Vec<u32> {
    let dp = o.dbgprint.then(dbgprint);
    let mut lat = Vec::with_capacity(o.count);
    let mut msg = String::with_capacity(o.size + 32);
    let period = (o.rate > 0).then(|| Duration::from_nanos(1_000_000_000 / o.rate));
    let start = Instant::now();
    for i in 0..o.count {
        msg.clear();
        use std::fmt::Write;
        let _ = write!(msg, "dbgspam t{t} #{i} ");
        while msg.len() < o.size {
            msg.push('x');
        }
        if o.newline {
            msg.push('\n');
        }
        let t0 = Instant::now();
        emit(&o, &msg, dp);
        lat.push(t0.elapsed().as_nanos().min(u32::MAX as u128) as u32);
        if let Some(p) = period {
            let due = start + p * (i as u32 + 1);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
        }
    }
    lat
}

fn pct(sorted: &[u32], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i] as f64 / 1000.0
}

fn main() {
    let mut o = Opts {
        count: 100_000,
        threads: 1,
        size: 64,
        wide: false,
        newline: false,
        dbgprint: false,
        rate: 0,
    };
    let mut run_demo = false;
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut num = || {
            it.next()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or_else(|| usage_exit())
        };
        match a.as_str() {
            "-n" => o.count = num() as usize,
            "-t" => o.threads = (num() as usize).max(1),
            "-s" => o.size = num() as usize,
            "--rate" => o.rate = num(),
            "--wide" => o.wide = true,
            "--newline" => o.newline = true,
            "--dbgprint" => o.dbgprint = true,
            "--demo" => run_demo = true,
            _ => usage_exit(),
        }
    }
    if run_demo {
        demo(&o);
        return;
    }

    let start = Instant::now();
    let handles: Vec<_> = (0..o.threads)
        .map(|t| {
            let o = o.clone();
            std::thread::spawn(move || worker(o, t))
        })
        .collect();
    let mut lat: Vec<u32> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    let elapsed = start.elapsed();
    lat.sort_unstable();
    let total = lat.len();
    println!(
        "{total} messages, {} threads, {} bytes, {:.3} s → {:.0} msg/s",
        o.threads,
        o.size,
        elapsed.as_secs_f64(),
        total as f64 / elapsed.as_secs_f64()
    );
    println!(
        "sender latency µs: p50 {:.1}  p99 {:.1}  p99.9 {:.1}  max {:.1}",
        pct(&lat, 0.5),
        pct(&lat, 0.99),
        pct(&lat, 0.999),
        pct(&lat, 1.0)
    );
}

fn usage_exit() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2);
}
