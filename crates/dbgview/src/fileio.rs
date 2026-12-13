//! Saving the visible lines and loading log files into the store.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use dbgview_core::ingest::{LineBatch, UNKNOWN_PROC};
use dbgview_core::logfile::{format_tsv, parse_line};
use dbgview_core::store::{NameMap, Store};
use dbgview_core::text::decode_into;
use dbgview_core::time::{LocalClock, TICKS_PER_DAY, now};

/// Writes the visible lines; returns how many.
pub fn save_view(path: &Path, store: &Store, clock: &LocalClock) -> io::Result<u64> {
    let mut w = BufWriter::with_capacity(1 << 20, File::create(path)?);
    let (start, end) = store.view_range();
    let mut buf = String::new();
    let mut n = 0;
    for abs in start..end {
        let Some(l) = store.view_line(abs) else {
            continue;
        };
        buf.clear();
        format_tsv(&mut buf, clock, &l);
        w.write_all(buf.as_bytes())?;
        n += 1;
    }
    w.flush()?;
    Ok(n)
}

fn decode_file(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let mut s = String::with_capacity(bytes.len());
    decode_into(bytes, &mut s, &mut Vec::new());
    s
}

/// Replaces the store contents with a log file (ours or DebugView's). Returns line count.
pub fn load_into(path: &Path, store: &mut Store, clock: &LocalClock) -> io::Result<usize> {
    let text = decode_file(&std::fs::read(path)?);
    let local_now = clock.to_local(now());
    let today = local_now - local_now % TICKS_PER_DAY;
    let base = now();

    store.clear();
    let mut map = NameMap::default();
    let mut names: HashMap<&str, u32> = HashMap::new();
    let mut batch = LineBatch::default();
    let mut last_time = base;
    let mut count = 0;
    for raw in text.lines() {
        if raw.is_empty() {
            continue;
        }
        let (time, pid, process, src, body) = match parse_line(raw, clock, today, base) {
            Some(p) => (p.time, p.pid, p.process, p.src, p.text),
            None => (last_time, 0, "", dbgview_core::capture::Source::File, raw),
        };
        last_time = time;
        let proc = if process.is_empty() {
            UNKNOWN_PROC
        } else {
            let next = names.len() as u32 + 1;
            *names.entry(process).or_insert_with(|| {
                batch.new_names.push(process.into());
                next
            })
        };
        batch.push_line(time, pid, proc, src, &[body]);
        count += 1;
        if batch.lines.len() >= 65_536 {
            store.append(&batch, &mut map);
            batch.clear();
        }
    }
    store.append(&batch, &mut map);
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbgview_core::capture::Source;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("dbgview-rs-{}-{name}", std::process::id()))
    }

    #[test]
    fn save_then_load_restores_lines() {
        let clock = LocalClock::new();
        let mut a = Store::new(0);
        let mut b = LineBatch::default();
        b.new_names.push("app.exe".into());
        let t = now();
        b.push_line(t, 10, 1, Source::Local, &["hello\tworld"]);
        b.push_line(t + 15, 4, 0, Source::Kernel, &["драйвер: ok"]);
        a.append(&b, &mut NameMap::default());
        let path = temp("roundtrip.log");
        assert_eq!(save_view(&path, &a, &clock).unwrap(), 2);

        let mut loaded = Store::new(0);
        assert_eq!(load_into(&path, &mut loaded, &clock).unwrap(), 2);
        std::fs::remove_file(&path).unwrap();
        let l0 = loaded.view_line(0).unwrap();
        let l1 = loaded.view_line(1).unwrap();
        // Saved times have microsecond precision.
        assert_eq!(
            (l0.time / 10, l0.pid, l0.process, l0.src, l0.text),
            (t / 10, 10, "app.exe", Source::Local, "hello\tworld")
        );
        assert_eq!(
            (l1.pid, l1.process, l1.src, l1.text),
            (4, "<unknown>", Source::Kernel, "драйвер: ok")
        );
    }

    #[test]
    fn loads_utf16_debugview_log() {
        let path = temp("dv.log");
        let text = "00000000\t0.00000000\t[1234] first\r\n00000001\t0.50000000\t[1234] второй\r\nnot a record\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        std::fs::write(&path, bytes).unwrap();
        let mut s = Store::new(0);
        assert_eq!(load_into(&path, &mut s, &LocalClock::new()).unwrap(), 3);
        std::fs::remove_file(&path).unwrap();
        let (a, b, c) = (
            s.view_line(0).unwrap(),
            s.view_line(1).unwrap(),
            s.view_line(2).unwrap(),
        );
        assert_eq!((a.pid, a.text, a.src), (1234, "first", Source::File));
        assert_eq!(b.text, "второй");
        assert_eq!(b.time - a.time, 5_000_000);
        assert_eq!((c.text, c.time), ("not a record", b.time));
    }
}
