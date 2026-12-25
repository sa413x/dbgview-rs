//! End-to-end: OutputDebugString in this process → DBWIN reader → ingest → sink.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dbgview_core::capture::{CaptureError, DbwinCapture, Source};
use dbgview_core::ingest::{Ingest, IngestShared, LineBatch, Sink};
use windows_sys::Win32::System::Diagnostics::Debug::{OutputDebugStringA, OutputDebugStringW};

/// (process, text, source) per line.
type Lines = Vec<(String, String, Source)>;

#[derive(Clone, Default)]
struct Collect(Arc<Mutex<(Vec<Box<str>>, Lines)>>);

impl Sink for Collect {
    fn push(&mut self, b: &LineBatch) {
        let mut g = self.0.lock().unwrap();
        if g.0.is_empty() {
            g.0.push("<unknown>".into());
        }
        g.0.extend(b.new_names.iter().cloned());
        for m in &b.lines {
            let name = g.0[m.proc as usize].to_string();
            g.1.push((name, b.line(m).to_owned(), m.src));
        }
    }
}

fn ods_a(s: &str) {
    let z = format!("{s}\0");
    unsafe { OutputDebugStringA(z.as_ptr()) };
}

fn ods_w(s: &str) {
    let z: Vec<u16> = s.encode_utf16().chain(Some(0)).collect();
    unsafe { OutputDebugStringW(z.as_ptr()) };
}

#[test]
fn captures_own_output_in_order_with_process_name() {
    let sink = Collect::default();
    let shared = Arc::new(IngestShared::default());
    shared
        .merge_partial
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let ingest = Ingest::spawn(sink.clone(), shared);
    let cap = match DbwinCapture::start(Source::Local, ingest.sender()) {
        Ok(c) => c,
        Err(CaptureError::AlreadyRunning) => {
            eprintln!("skipped: another DBWIN reader is running");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    // A second reader in the same session must be refused, not silently share the buffer.
    assert_eq!(
        DbwinCapture::start(Source::Local, ingest.sender()).err(),
        Some(CaptureError::AlreadyRunning)
    );

    const N: usize = 2000;
    for i in 0..N {
        ods_a(&format!("dbwin-test {i}"));
    }
    ods_w("dbwin-test юникод 🦀\n");
    ods_a("dbwin-test frag-a ");
    ods_a("frag-b\n");
    let long = format!("dbwin-test long {}", "x".repeat(10_000));
    ods_a(&format!("{long}\n"));
    let long_utf8 = format!("dbwin-test utf-8 {}", "я".repeat(5_000));
    ods_a(&format!("{long_utf8}\n"));

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let n = sink.0.lock().unwrap().1.len();
        if n >= N + 4 || Instant::now() > deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(cap);
    drop(ingest);

    let g = sink.0.lock().unwrap();
    let ours: Vec<&(String, String, Source)> =
        g.1.iter()
            .filter(|l| l.1.starts_with("dbwin-test"))
            .collect();
    assert_eq!(ours.len(), N + 4, "every message arrives exactly once");
    for (i, l) in ours.iter().take(N).enumerate() {
        assert_eq!(l.1, format!("dbwin-test {i}"));
        assert_eq!(l.2, Source::Local);
    }
    let exe = std::env::current_exe().unwrap();
    let exe = exe.file_name().unwrap().to_string_lossy();
    assert!(
        ours[0].0.eq_ignore_ascii_case(&exe),
        "process name {} vs {exe}",
        ours[0].0
    );
    // OutputDebugStringW goes through the ANSI code page; ASCII must survive either way.
    assert!(ours[N].1.starts_with("dbwin-test "), "{}", ours[N].1);
    assert_eq!(ours[N + 1].1, "dbwin-test frag-a frag-b");
    assert_eq!(
        ours[N + 2].1,
        long,
        "messages longer than the 4 KiB buffer are reassembled"
    );
    assert_eq!(
        ours[N + 3].1,
        long_utf8,
        "characters cut by the 4 KiB buffer are reassembled"
    );
}
