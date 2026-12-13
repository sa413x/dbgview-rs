//! Ingest thread: raw captured messages → decoded, assembled lines → [`Sink`].
//!
//! Line assembly: a message may hold several lines (split on `\n`). DBWIN messages that
//! filled the whole buffer were split by the sender and are always joined with their
//! continuation. Optionally (`merge_partial`, off by default because processes that mix
//! terminated and unterminated messages would get unrelated messages glued together),
//! senders that terminate their messages with `\n` are treated as streams: an
//! unterminated message is a fragment joined with what follows (flushed after a short
//! timeout). Senders that never end with `\n` always get one line per message.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::{BatchTx, Input, NO_PID, RawBatch, Source};
use crate::hash::IdMap;
use crate::text::decode_into;

/// Process id 0 in every name table is reserved for unresolved processes.
pub const UNKNOWN_PROC: u32 = 0;
pub const UNKNOWN_NAME: &str = "<unknown>";
/// Longer lines are truncated.
pub const MAX_LINE: usize = 256 * 1024;
/// DBWIN messages at least this long filled the 4 KiB buffer and continue in the next one.
const DBWIN_FULL: usize = 4091;
const PARTIAL_FLUSH: Duration = Duration::from_millis(150);
const TICK: Duration = Duration::from_millis(50);
/// Upper bound of lines handed to the sink at once.
const PUSH_LINES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineMeta {
    pub time: u64,
    pub pid: u32,
    /// Index into the name table built from [`LineBatch::new_names`].
    pub proc: u32,
    pub off: u32,
    pub len: u32,
    pub src: Source,
}

/// Lines ready for display/logging. Names are announced once, in id order starting at 1;
/// a sink appends them to its own table so that `table[meta.proc]` is the name.
#[derive(Default, Debug)]
pub struct LineBatch {
    pub text: String,
    pub lines: Vec<LineMeta>,
    pub new_names: Vec<Box<str>>,
}

impl LineBatch {
    #[inline]
    pub fn line(&self, m: &LineMeta) -> &str {
        &self.text[m.off as usize..(m.off + m.len) as usize]
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.new_names.is_empty()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.lines.clear();
        self.new_names.clear();
    }

    /// Appends one line, truncating at [`MAX_LINE`] on a char boundary.
    pub fn push_line(&mut self, time: u64, pid: u32, proc: u32, src: Source, parts: &[&str]) {
        let off = self.text.len();
        for p in parts {
            self.text.push_str(p);
        }
        if self.text.len() - off > MAX_LINE {
            let mut end = off + MAX_LINE;
            while !self.text.is_char_boundary(end) {
                end -= 1;
            }
            self.text.truncate(end);
        }
        self.lines.push(LineMeta {
            time,
            pid,
            proc,
            off: off as u32,
            len: (self.text.len() - off) as u32,
            src,
        });
    }
}

pub trait Sink: Send + 'static {
    fn push(&mut self, batch: &LineBatch);
    /// Called when the input queue is drained (flush buffered output here).
    fn idle(&mut self) {}
}

/// Settings and counters shared with the front end.
#[derive(Debug)]
pub struct IngestShared {
    pub merge_partial: AtomicBool,
    /// Raw messages received from all sources.
    pub messages: AtomicU64,
    /// Lines produced.
    pub lines: AtomicU64,
}

impl Default for IngestShared {
    fn default() -> Self {
        IngestShared {
            merge_partial: AtomicBool::new(false),
            messages: AtomicU64::new(0),
            lines: AtomicU64::new(0),
        }
    }
}

pub struct Ingest {
    tx: BatchTx,
    thread: Option<JoinHandle<()>>,
}

impl Ingest {
    pub fn spawn<S: Sink>(sink: S, shared: Arc<IngestShared>) -> Ingest {
        let (tx, rx) = channel();
        let thread = std::thread::Builder::new()
            .name("ingest".into())
            .spawn(move || run(rx, sink, shared))
            .expect("spawn ingest thread");
        Ingest {
            tx,
            thread: Some(thread),
        }
    }

    /// Sender for capture sources.
    pub fn sender(&self) -> BatchTx {
        self.tx.clone()
    }
}

impl Drop for Ingest {
    fn drop(&mut self) {
        let _ = self.tx.send(Input::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run<S: Sink>(rx: Receiver<Input>, mut sink: S, shared: Arc<IngestShared>) {
    let mut asm = Assembler::default();
    let mut last_idle = Instant::now();
    'outer: loop {
        let first = match rx.recv_timeout(TICK) {
            Ok(i) => Some(i),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut next = first;
        while let Some(input) = next.take() {
            match input {
                Input::Batch(b) => {
                    asm.merge = shared.merge_partial.load(Ordering::Relaxed);
                    shared
                        .messages
                        .fetch_add(b.items.len() as u64, Ordering::Relaxed);
                    asm.feed(&b);
                }
                Input::Stop => break 'outer,
            }
            if asm.out.lines.len() >= PUSH_LINES {
                push(&mut asm.out, &mut sink, &shared);
            }
            next = match rx.try_recv() {
                Ok(i) => Some(i),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => break 'outer,
            };
        }
        asm.flush_partials(false);
        push(&mut asm.out, &mut sink, &shared);
        if last_idle.elapsed() >= TICK {
            sink.idle();
            last_idle = Instant::now();
        }
    }
    // Drain whatever the sources sent before stopping.
    while let Ok(Input::Batch(b)) = rx.try_recv() {
        asm.feed(&b);
    }
    asm.flush_partials(true);
    push(&mut asm.out, &mut sink, &shared);
    sink.idle();
}

fn push<S: Sink>(out: &mut LineBatch, sink: &mut S, shared: &IngestShared) {
    if out.is_empty() {
        return;
    }
    sink.push(out);
    shared
        .lines
        .fetch_add(out.lines.len() as u64, Ordering::Relaxed);
    out.clear();
}

struct PidState {
    pid: u32,
    src: Source,
    proc: u32,
    /// The sender terminates messages with `\n`: unterminated messages are fragments.
    newline_terminated: bool,
    partial: String,
    partial_time: u64,
    partial_since: Instant,
}

impl PidState {
    fn new(src: Source, pid: u32) -> Self {
        PidState {
            pid,
            src,
            proc: UNKNOWN_PROC,
            newline_terminated: false,
            partial: String::new(),
            partial_time: 0,
            partial_since: Instant::now(),
        }
    }

    #[inline]
    fn emit(&mut self, out: &mut LineBatch, seg: &str, time: u64) {
        let seg = seg.strip_suffix('\r').unwrap_or(seg);
        if self.partial.is_empty() {
            out.push_line(time, self.pid, self.proc, self.src, &[seg]);
        } else {
            out.push_line(
                self.partial_time,
                self.pid,
                self.proc,
                self.src,
                &[&self.partial, seg],
            );
            self.partial.clear();
        }
    }

    fn append_partial(&mut self, seg: &str, time: u64) {
        if self.partial.is_empty() {
            self.partial_time = time;
            self.partial_since = Instant::now();
        }
        if self.partial.len() < MAX_LINE {
            self.partial.push_str(seg);
        }
    }
}

/// Decoding and line assembly state. Public for tests and offline use.
pub struct Assembler {
    pids: IdMap<u64, PidState>,
    names: IdMap<Box<str>, u32>,
    next_name: u32,
    dec: String,
    scratch: Vec<u16>,
    pub out: LineBatch,
    pub merge: bool,
}

impl Default for Assembler {
    fn default() -> Self {
        Assembler {
            pids: IdMap::default(),
            names: IdMap::default(),
            next_name: UNKNOWN_PROC + 1,
            dec: String::new(),
            scratch: Vec::new(),
            out: LineBatch::default(),
            merge: false,
        }
    }
}

impl Assembler {
    pub fn feed(&mut self, b: &RawBatch) {
        let mut names = b.names.iter().peekable();
        let mut off = 0usize;
        for (i, it) in b.items.iter().enumerate() {
            while let Some(n) = names.next_if(|n| n.at as usize <= i) {
                self.set_name(b.src, n.pid, &n.name);
            }
            let bytes = &b.bytes[off..off + it.len as usize];
            off += it.len as usize;
            let full = b.src.is_dbwin() && bytes.len() >= DBWIN_FULL;
            let mut dec = std::mem::take(&mut self.dec);
            dec.clear();
            decode_into(bytes, &mut dec, &mut self.scratch);
            self.message(b.src, it.pid, it.time, full, &dec);
            self.dec = dec;
        }
        for n in names {
            self.set_name(b.src, n.pid, &n.name);
        }
    }

    fn state(&mut self, src: Source, pid: u32) -> &mut PidState {
        let key = (src as u64) << 32 | pid as u64;
        if !self.pids.contains_key(&key) {
            let mut st = PidState::new(src, pid);
            if pid == NO_PID {
                // No sender: an empty process name rather than "<unknown>".
                st.proc = self.intern("");
            }
            self.pids.insert(key, st);
        }
        self.pids.get_mut(&key).expect("inserted above")
    }

    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.names.get(name) {
            return id;
        }
        let id = self.next_name;
        self.next_name += 1;
        self.names.insert(name.into(), id);
        self.out.new_names.push(name.into());
        id
    }

    /// A (possibly new) process now owns `pid`: finish the old owner's fragment.
    fn set_name(&mut self, src: Source, pid: u32, name: &str) {
        let id = self.intern(name);
        let Assembler { pids, out, .. } = self;
        let st = pids
            .entry((src as u64) << 32 | pid as u64)
            .or_insert_with(|| PidState::new(src, pid));
        if !st.partial.is_empty() {
            let t = st.partial_time;
            st.emit(out, "", t);
        }
        st.proc = id;
        st.newline_terminated = false;
    }

    fn message(&mut self, src: Source, pid: u32, time: u64, full: bool, text: &str) {
        let merge = self.merge;
        self.state(src, pid);
        let Assembler { pids, out, .. } = self;
        let st = pids
            .get_mut(&((src as u64) << 32 | pid as u64))
            .expect("state exists");
        if text.ends_with('\n') {
            st.newline_terminated = true;
        }
        let mut rest = text;
        while let Some(p) = rest.find('\n') {
            st.emit(out, &rest[..p], time);
            rest = &rest[p + 1..];
        }
        if rest.is_empty() {
            return;
        }
        if full || (merge && st.newline_terminated) {
            st.append_partial(rest, time);
        } else {
            st.emit(out, rest, time);
        }
    }

    /// Emits fragments older than the flush timeout (all of them when `all`).
    pub fn flush_partials(&mut self, all: bool) {
        let Assembler { pids, out, .. } = self;
        for st in pids.values_mut() {
            if !st.partial.is_empty() && (all || st.partial_since.elapsed() >= PARTIAL_FLUSH) {
                let t = st.partial_time;
                st.emit(out, "", t);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch(src: Source, msgs: &[(u32, &str)]) -> RawBatch {
        let mut b = RawBatch::new(src);
        for (i, (pid, text)) in msgs.iter().enumerate() {
            b.push(i as u64 + 1, *pid, text.as_bytes());
        }
        b
    }

    fn lines(a: &Assembler) -> Vec<(u32, &str)> {
        a.out.lines.iter().map(|m| (m.pid, a.out.line(m))).collect()
    }

    #[test]
    fn one_line_per_message_without_newlines() {
        let mut a = Assembler::default();
        a.feed(&batch(Source::Local, &[(1, "a"), (1, "b"), (2, "c")]));
        assert_eq!(lines(&a), [(1, "a"), (1, "b"), (2, "c")]);
    }

    #[test]
    fn splits_multiline_and_strips_cr() {
        let mut a = Assembler::default();
        a.feed(&batch(Source::Local, &[(1, "x\r\ny\n\nz")]));
        assert_eq!(lines(&a), [(1, "x"), (1, "y"), (1, ""), (1, "z")]);
    }

    #[test]
    fn merges_fragments_of_newline_terminated_senders() {
        let mut a = Assembler {
            merge: true,
            ..Default::default()
        };
        a.feed(&batch(
            Source::Local,
            &[(1, "first\n"), (1, "foo"), (2, "other"), (1, "bar\n")],
        ));
        assert_eq!(lines(&a), [(1, "first"), (2, "other"), (1, "foobar")]);
        // The merged line keeps the timestamp of its first fragment.
        assert_eq!(a.out.lines[2].time, 2);
    }

    #[test]
    fn merge_disabled_keeps_fragments_apart() {
        let mut a = Assembler::default();
        a.feed(&batch(
            Source::Local,
            &[(1, "first\n"), (1, "foo"), (1, "bar\n")],
        ));
        assert_eq!(lines(&a), [(1, "first"), (1, "foo"), (1, "bar")]);
    }

    #[test]
    fn full_dbwin_buffers_are_joined_even_without_merge() {
        let long = "x".repeat(DBWIN_FULL);
        let mut a = Assembler::default();
        a.feed(&batch(Source::Local, &[(1, &long), (1, "tail")]));
        assert_eq!(a.out.lines.len(), 1);
        assert_eq!(a.out.line(&a.out.lines[0]).len(), DBWIN_FULL + 4);
    }

    #[test]
    fn pending_fragment_flushes() {
        let mut a = Assembler {
            merge: true,
            ..Default::default()
        };
        a.feed(&batch(Source::Local, &[(1, "a\n"), (1, "dangling")]));
        assert_eq!(lines(&a), [(1, "a")]);
        a.flush_partials(true);
        assert_eq!(lines(&a), [(1, "a"), (1, "dangling")]);
    }

    #[test]
    fn new_owner_of_pid_resets_state_and_names_are_interned_once() {
        let mut a = Assembler {
            merge: true,
            ..Default::default()
        };
        let mut b = batch(Source::Local, &[(7, "a\n"), (7, "frag")]);
        b.names.push(crate::capture::NewName {
            at: 0,
            pid: 7,
            name: "one.exe".into(),
        });
        a.feed(&b);
        let mut b = RawBatch::new(Source::Local);
        b.name(7, "two.exe".into());
        b.push(9, 7, b"hello");
        b.name(8, "one.exe".into());
        b.push(10, 8, b"x");
        a.feed(&b);
        // "frag" belonged to the previous owner and is flushed under its name.
        let got: Vec<_> = a
            .out
            .lines
            .iter()
            .map(|m| (m.proc, a.out.line(m)))
            .collect();
        assert_eq!(got, [(1, "a"), (1, "frag"), (2, "hello"), (1, "x")]);
        assert_eq!(
            a.out.new_names,
            ["one.exe".into(), "two.exe".into()] as [Box<str>; 2]
        );
    }

    #[test]
    fn truncates_long_lines_on_char_boundary() {
        let mut out = LineBatch::default();
        let s = "я".repeat(MAX_LINE); // 2 bytes per char
        out.push_line(0, 0, 0, Source::Local, &[&s, "tail"]);
        let l = out.line(&out.lines[0]);
        assert!(l.len() <= MAX_LINE && l.chars().all(|c| c == 'я'));
    }
}
