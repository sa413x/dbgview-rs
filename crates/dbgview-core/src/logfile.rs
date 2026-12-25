//! Log file format and rotating writer.
//!
//! Format (UTF-8, CRLF, tab-separated, message last so it may contain tabs):
//! `seq  YYYY-MM-DD HH:MM:SS.ffffff  pid  process  source  message`
//! (pid and process are empty for [`NO_PID`] lines; JSON writes `"pid":null`).
//! The reader also accepts DebugView's `seq  time  [pid] message` logs.

use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::capture::{NO_PID, Pid, Source};
use crate::store::LineRef;
use crate::time::{
    LocalClock, TICKS_PER_DAY, TICKS_PER_SEC, fmt_datetime, parse_clock, parse_datetime,
};

/// Appends one TSV record (with CRLF) to `out`.
pub fn format_tsv(out: &mut String, clock: &LocalClock, l: &LineRef) {
    let _ = write!(out, "{}\t", l.seq);
    fmt_datetime(out, clock.to_local(l.time));
    let _ = write!(out, "\t{}\t{}\t{}\t", Pid(l.pid), l.process, l.src.tag());
    push_sanitized(out, l.text);
    out.push_str("\r\n");
}

/// Appends one JSON object (with LF).
pub fn format_json(out: &mut String, clock: &LocalClock, l: &LineRef) {
    let _ = write!(out, "{{\"seq\":{},\"time\":\"", l.seq);
    fmt_datetime(out, clock.to_local(l.time));
    if l.pid == NO_PID {
        out.push_str("\",\"pid\":null,\"process\":");
    } else {
        let _ = write!(out, "\",\"pid\":{},\"process\":", l.pid);
    }
    json_str(out, l.process);
    let _ = write!(out, ",\"source\":\"{}\",\"msg\":", l.src.tag());
    json_str(out, l.text);
    out.push_str("}\n");
}

fn push_sanitized(out: &mut String, text: &str) {
    if text.bytes().any(|b| b == b'\r' || b == b'\n') {
        out.extend(
            text.chars()
                .map(|c| if c == '\r' || c == '\n' { ' ' } else { c }),
        );
    } else {
        out.push_str(text);
    }
}

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// One parsed log line. `time` is UTC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLine<'a> {
    pub time: u64,
    pub pid: u32,
    pub process: &'a str,
    pub src: Source,
    pub text: &'a str,
}

/// Parses a line of our format or of a DebugView log. `today` (local midnight ticks)
/// dates DebugView clock times; `base` (UTC) anchors DebugView elapsed times.
pub fn parse_line<'a>(
    line: &'a str,
    clock: &LocalClock,
    today: u64,
    base: u64,
) -> Option<ParsedLine<'a>> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let mut f = line.splitn(6, '\t');
    let (seq, time) = (f.next()?, f.next()?);
    seq.trim().parse::<u64>().ok()?;
    if let (Some(pid), Some(process), Some(src), Some(text)) =
        (f.next(), f.next(), f.next(), f.next())
        && let (Some(local), Ok(pid)) = (
            parse_datetime(time),
            if pid.is_empty() {
                Ok(NO_PID)
            } else {
                pid.parse::<u32>()
            },
        )
    {
        return Some(ParsedLine {
            time: clock.to_utc(local),
            pid,
            process,
            src: Source::from_tag(src).unwrap_or(Source::File),
            text,
        });
    }
    // DebugView: `seq \t time \t text`; time is a clock time or elapsed seconds.
    let rest = line.get(seq.len() + time.len() + 2..)?;
    let time = time.trim();
    let utc = if time.contains(':') {
        clock.to_utc(today + parse_clock(time)? % TICKS_PER_DAY)
    } else {
        let secs: f64 = time.parse().ok()?;
        base.wrapping_add((secs * TICKS_PER_SEC as f64) as i64 as u64)
    };
    let (pid, text) = match rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
        Some((p, t)) if p.trim().parse::<u32>().is_ok() => {
            (p.trim().parse().unwrap_or(0), t.trim_start())
        }
        _ => (0, rest),
    };
    Some(ParsedLine {
        time: utc,
        pid,
        process: "",
        src: Source::File,
        text,
    })
}

/// Buffered log writer with optional size-based rotation (`file.log` → `file.1.log` …).
pub struct LogWriter {
    path: PathBuf,
    out: BufWriter<File>,
    written: u64,
    rotate_at: u64,
    keep: u32,
    seq: u64,
    clock: LocalClock,
    line: String,
    /// First write error; writing stops after it.
    pub error: Option<String>,
}

impl LogWriter {
    /// `rotate_at` of 0 disables rotation.
    pub fn open(path: &Path, append: bool, rotate_at: u64, keep: u32) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .append(append)
            .truncate(!append)
            .open(path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(LogWriter {
            path: path.to_owned(),
            out: BufWriter::with_capacity(256 * 1024, file),
            written,
            rotate_at,
            keep: keep.max(1),
            seq: 0,
            clock: LocalClock::new(),
            line: String::new(),
            error: None,
        })
    }

    /// Changes the rotation of a running log (see [`LogWriter::open`]).
    pub fn set_rotation(&mut self, rotate_at: u64, keep: u32) {
        self.rotate_at = rotate_at;
        self.keep = keep.max(1);
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&mut self, time: u64, pid: u32, process: &str, src: Source, text: &str) {
        if self.error.is_some() {
            return;
        }
        self.line.clear();
        let rec = LineRef {
            seq: self.seq,
            time,
            pid,
            process,
            src,
            text,
        };
        format_tsv(&mut self.line, &self.clock, &rec);
        self.seq += 1;
        if let Err(e) = self.out.write_all(self.line.as_bytes()) {
            self.error = Some(e.to_string());
            return;
        }
        self.written += self.line.len() as u64;
        if self.rotate_at > 0
            && self.written >= self.rotate_at
            && let Err(e) = self.rotate()
        {
            self.error = Some(e.to_string());
        }
    }

    fn rotated(&self, n: u32) -> PathBuf {
        let stem = self
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = match self.path.extension() {
            Some(ext) => format!("{stem}.{n}.{}", ext.to_string_lossy()),
            None => format!("{stem}.{n}"),
        };
        self.path.with_file_name(name)
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.out.flush()?;
        // The current file must be closed before it can be renamed.
        let nul = BufWriter::new(OpenOptions::new().write(true).open("NUL")?);
        drop(std::mem::replace(&mut self.out, nul));
        let _ = std::fs::remove_file(self.rotated(self.keep));
        for n in (1..self.keep).rev() {
            let _ = std::fs::rename(self.rotated(n), self.rotated(n + 1));
        }
        std::fs::rename(&self.path, self.rotated(1))?;
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.out = BufWriter::with_capacity(256 * 1024, file);
        self.written = 0;
        Ok(())
    }

    pub fn flush(&mut self) {
        if self.error.is_none()
            && let Err(e) = self.out.flush()
        {
            self.error = Some(e.to_string());
        }
    }
}

impl Drop for LogWriter {
    fn drop(&mut self) {
        let _ = self.out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tsv_round_trip() {
        let clock = LocalClock::utc();
        let mut s = String::new();
        let t = parse_datetime("2026-12-13 10:20:30.123456").unwrap();
        let rec = LineRef {
            seq: 7,
            time: t,
            pid: 42,
            process: "app.exe",
            src: Source::Kernel,
            text: "a\tb\rc",
        };
        format_tsv(&mut s, &clock, &rec);
        assert_eq!(
            s,
            "7\t2026-12-13 10:20:30.123456\t42\tapp.exe\tkernel\ta\tb c\r\n"
        );
        let p = parse_line(s.trim_end_matches('\n'), &clock, 0, 0).unwrap();
        assert_eq!(
            p,
            ParsedLine {
                time: t,
                pid: 42,
                process: "app.exe",
                src: Source::Kernel,
                text: "a\tb c"
            }
        );
        // Lines without a sender keep an empty pid and process through a reload.
        s.clear();
        let rec = LineRef {
            pid: NO_PID,
            process: "",
            ..rec
        };
        format_tsv(&mut s, &clock, &rec);
        assert_eq!(s, "7\t2026-12-13 10:20:30.123456\t\t\tkernel\ta\tb c\r\n");
        let p = parse_line(s.trim_end_matches('\n'), &clock, 0, 0).unwrap();
        assert_eq!((p.pid, p.process, p.text), (NO_PID, "", "a\tb c"));
        s.clear();
        format_json(&mut s, &clock, &rec);
        assert!(s.contains("\"pid\":null,\"process\":\"\""), "{s}");
    }

    #[test]
    fn parses_debugview_logs() {
        let clock = LocalClock::utc();
        let today = parse_datetime("2026-12-13 00:00:00").unwrap();
        let p = parse_line(
            "00000012\t10:00:01.500\t[1234] hello\tworld",
            &clock,
            today,
            0,
        )
        .unwrap();
        assert_eq!((p.pid, p.text), (1234, "hello\tworld"));
        assert_eq!(p.time, today + 36_001 * TICKS_PER_SEC + TICKS_PER_SEC / 2);
        let p = parse_line("3\t1.25000000\tno pid", &clock, today, 1000).unwrap();
        assert_eq!((p.time, p.pid, p.text), (1000 + 12_500_000, 0, "no pid"));
    }

    #[test]
    fn json_escapes() {
        let mut s = String::new();
        let rec = LineRef {
            seq: 1,
            time: 0,
            pid: 2,
            process: "p\"",
            src: Source::Local,
            text: "a\\b\n\u{1}",
        };
        format_json(&mut s, &LocalClock::utc(), &rec);
        assert_eq!(
            s,
            "{\"seq\":1,\"time\":\"1601-01-01 00:00:00.000000\",\"pid\":2,\"process\":\"p\\\"\",\
             \"source\":\"local\",\"msg\":\"a\\\\b\\n\\u0001\"}\n"
        );
    }

    #[test]
    fn rotation_keeps_n_files() {
        let dir = std::env::temp_dir().join(format!("dbgview-rs-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cap.log");
        let mut w = LogWriter::open(&path, false, 200, 2).unwrap();
        for i in 0..50 {
            w.write(0, 1, "p", Source::Local, &format!("message {i}"));
        }
        w.flush();
        assert!(w.error.is_none(), "{:?}", w.error);
        drop(w);
        assert!(path.exists());
        assert!(dir.join("cap.1.log").exists());
        assert!(dir.join("cap.2.log").exists());
        assert!(!dir.join("cap.3.log").exists());
        let last = std::fs::read_to_string(&path).unwrap();
        assert!(last.is_empty() || last.contains("message 49"), "{last}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
