//! In-memory line store for the GUI: chunked text arena + fixed-size records, a memory
//! budget with oldest-first eviction, and a filtered view maintained incrementally.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, RwLock};

use crate::capture::Source;
use crate::filter::FilterSet;
use crate::hash::IdMap;
use crate::ingest::{LineBatch, MAX_LINE, Sink, UNKNOWN_NAME, UNKNOWN_PROC};
use crate::logfile::LogWriter;

const CHUNK: usize = 1 << 20;
const _: () = assert!(MAX_LINE <= CHUNK);

#[derive(Clone, Copy, Debug)]
struct Rec {
    time: u64,
    /// Global arena offset: chunk number * CHUNK + offset in chunk.
    off: u64,
    len: u32,
    pid: u32,
    proc: u32,
    src: Source,
}

/// A stored line borrowed from the store.
#[derive(Clone, Copy, Debug)]
pub struct LineRef<'a> {
    pub seq: u64,
    pub time: u64,
    pub pid: u32,
    pub process: &'a str,
    pub src: Source,
    pub text: &'a str,
}

/// Translation from a producer's name ids to store name ids (see [`LineBatch`]).
#[derive(Debug, Clone)]
pub struct NameMap(Vec<u32>);

impl Default for NameMap {
    fn default() -> Self {
        NameMap(vec![UNKNOWN_PROC])
    }
}

pub struct Store {
    chunks: VecDeque<Vec<u8>>,
    first_chunk: u64,
    recs: VecDeque<Rec>,
    first_seq: u64,
    names: Vec<Box<str>>,
    name_ids: IdMap<Box<str>, u32>,
    filter: Arc<FilterSet>,
    /// Sequence numbers of visible lines; `None` when every line is visible.
    view: Option<VecDeque<u64>>,
    /// Absolute index of `view[0]` (counts entries evicted from the view).
    view_start: u64,
    generation: u64,
    epoch: Option<u64>,
    limit: usize,
}

impl Store {
    pub fn new(limit_bytes: usize) -> Self {
        Store {
            chunks: VecDeque::new(),
            first_chunk: 0,
            recs: VecDeque::new(),
            first_seq: 0,
            names: vec![UNKNOWN_NAME.into()],
            name_ids: IdMap::default(),
            filter: Arc::new(FilterSet::default()),
            view: None,
            view_start: 0,
            generation: 0,
            epoch: None,
            limit: limit_bytes.max(4 * CHUNK),
        }
    }

    fn intern(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.name_ids.get(name) {
            return id;
        }
        let id = self.names.len() as u32;
        self.names.push(name.into());
        self.name_ids.insert(name.into(), id);
        id
    }

    /// Appends a batch whose name ids are translated through `map`.
    pub fn append(&mut self, b: &LineBatch, map: &mut NameMap) {
        for n in &b.new_names {
            let id = self.intern(n);
            map.0.push(id);
        }
        let filter = self.filter.clone();
        for m in &b.lines {
            let text = b.line(m);
            let len = text.len();
            // A full chunk takes nothing, not even an empty line: its offset would
            // already belong to the next chunk.
            let fits = self
                .chunks
                .back()
                .is_some_and(|c| c.len() < CHUNK && c.len() + len <= CHUNK);
            if !fits {
                self.chunks.push_back(Vec::with_capacity(CHUNK));
            }
            let chunk_no = self.first_chunk + self.chunks.len() as u64 - 1;
            let chunk = self.chunks.back_mut().expect("chunk");
            let off = chunk_no * CHUNK as u64 + chunk.len() as u64;
            chunk.extend_from_slice(text.as_bytes());
            let proc = map.0.get(m.proc as usize).copied().unwrap_or(UNKNOWN_PROC);
            let seq = self.first_seq + self.recs.len() as u64;
            self.recs.push_back(Rec {
                time: m.time,
                off,
                len: len as u32,
                pid: m.pid,
                proc,
                src: m.src,
            });
            if let Some(v) = &mut self.view
                && filter.passes(&self.names[proc as usize], text)
            {
                v.push_back(seq);
            }
            self.epoch.get_or_insert(m.time);
        }
        while self.mem_bytes() > self.limit && self.chunks.len() > 1 {
            self.evict_chunk();
        }
    }

    fn evict_chunk(&mut self) {
        self.chunks.pop_front();
        self.first_chunk += 1;
        let boundary = self.first_chunk * CHUNK as u64;
        while self.recs.front().is_some_and(|r| r.off < boundary) {
            self.recs.pop_front();
            self.first_seq += 1;
        }
        if let Some(v) = &mut self.view {
            while v.front().is_some_and(|&s| s < self.first_seq) {
                v.pop_front();
                self.view_start += 1;
            }
        }
    }

    /// Approximate heap usage counted against the limit.
    pub fn mem_bytes(&self) -> usize {
        self.chunks.len() * CHUNK
            + self.recs.len() * size_of::<Rec>()
            + self.view.as_ref().map_or(0, |v| v.len() * 8)
    }

    pub fn set_limit(&mut self, bytes: usize) {
        self.limit = bytes.max(4 * CHUNK);
        while self.mem_bytes() > self.limit && self.chunks.len() > 1 {
            self.evict_chunk();
        }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Removes every line; numbering restarts at 0.
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.recs.clear();
        self.first_chunk = 0;
        self.first_seq = 0;
        self.view_start = 0;
        if let Some(v) = &mut self.view {
            v.clear();
        }
        self.epoch = None;
        self.generation += 1;
    }

    /// Replaces the filter and rebuilds the view (in parallel for large stores).
    pub fn set_filter(&mut self, filter: Arc<FilterSet>) {
        self.filter = filter;
        self.generation += 1;
        self.view_start = 0;
        if self.filter.shows_all() {
            self.view = None;
            return;
        }
        let n = self.recs.len();
        let threads = std::thread::available_parallelism()
            .map_or(1, |p| p.get())
            .min(16);
        let threads = if n < 50_000 { 1 } else { threads };
        let per = n.div_ceil(threads.max(1)).max(1);
        let this = &*self;
        let parts: Vec<Vec<u64>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..n)
                .step_by(per)
                .map(|start| {
                    s.spawn(move || {
                        let end = (start + per).min(n);
                        (start..end)
                            .filter(|&i| {
                                let r = &this.recs[i];
                                this.filter
                                    .passes(&this.names[r.proc as usize], this.text(r))
                            })
                            .map(|i| this.first_seq + i as u64)
                            .collect()
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("filter worker"))
                .collect()
        });
        let mut v = VecDeque::with_capacity(parts.iter().map(Vec::len).sum());
        for p in parts {
            v.extend(p);
        }
        self.view = Some(v);
    }

    pub fn filter(&self) -> &Arc<FilterSet> {
        &self.filter
    }

    #[inline]
    fn text(&self, r: &Rec) -> &str {
        let chunk = &self.chunks[(r.off / CHUNK as u64 - self.first_chunk) as usize];
        let start = (r.off % CHUNK as u64) as usize;
        // Only whole `str`s are ever written; validation is a cheap SIMD scan.
        std::str::from_utf8(&chunk[start..start + r.len as usize]).unwrap_or("")
    }

    /// Bumped on clear and filter changes: view indices are invalidated.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Visible lines as absolute indices `[start, end)`; `start` grows on eviction.
    pub fn view_range(&self) -> (u64, u64) {
        match &self.view {
            None => (self.first_seq, self.first_seq + self.recs.len() as u64),
            Some(v) => (self.view_start, self.view_start + v.len() as u64),
        }
    }

    /// Sequence number of the visible line at absolute index `abs`.
    #[inline]
    pub fn view_seq(&self, abs: u64) -> Option<u64> {
        match &self.view {
            None => (abs >= self.first_seq && abs < self.first_seq + self.recs.len() as u64)
                .then_some(abs),
            Some(v) => abs
                .checked_sub(self.view_start)
                .and_then(|i| v.get(i as usize).copied()),
        }
    }

    #[inline]
    pub fn line(&self, seq: u64) -> Option<LineRef<'_>> {
        let r = self.recs.get(seq.checked_sub(self.first_seq)? as usize)?;
        Some(LineRef {
            seq,
            time: r.time,
            pid: r.pid,
            process: &self.names[r.proc as usize],
            src: r.src,
            text: self.text(r),
        })
    }

    /// Visible line at absolute index `abs`.
    #[inline]
    pub fn view_line(&self, abs: u64) -> Option<LineRef<'_>> {
        self.line(self.view_seq(abs)?)
    }

    pub fn total(&self) -> usize {
        self.recs.len()
    }

    /// Time of the first line since the last clear (base for elapsed time).
    pub fn epoch(&self) -> Option<u64> {
        self.epoch
    }
}

/// Feeds the GUI store and the optional log file.
pub struct StoreSink {
    pub store: Arc<RwLock<Store>>,
    pub log: Arc<Mutex<Option<LogWriter>>>,
    map: NameMap,
    /// Names by ingest id, for the log writer (no store lock needed).
    names: Vec<Box<str>>,
}

impl StoreSink {
    pub fn new(store: Arc<RwLock<Store>>, log: Arc<Mutex<Option<LogWriter>>>) -> Self {
        StoreSink {
            store,
            log,
            map: NameMap::default(),
            names: vec![UNKNOWN_NAME.into()],
        }
    }
}

impl Sink for StoreSink {
    fn push(&mut self, b: &LineBatch) {
        self.names.extend(b.new_names.iter().cloned());
        self.store
            .write()
            .expect("store lock")
            .append(b, &mut self.map);
        if let Some(w) = self.log.lock().expect("log lock").as_mut() {
            for m in &b.lines {
                w.write(
                    m.time,
                    m.pid,
                    &self.names[m.proc as usize],
                    m.src,
                    b.line(m),
                );
            }
        }
    }

    fn idle(&mut self) {
        if let Some(w) = self.log.lock().expect("log lock").as_mut() {
            w.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::Matcher;

    fn batch(lines: &[(&str, &str)]) -> LineBatch {
        let mut b = LineBatch::default();
        let mut names: Vec<&str> = Vec::new();
        for (i, (proc, text)) in lines.iter().enumerate() {
            let id = match names.iter().position(|n| n == proc) {
                Some(p) => p as u32 + 1,
                None => {
                    names.push(proc);
                    b.new_names.push((*proc).into());
                    names.len() as u32
                }
            };
            b.push_line(i as u64, 10 + id, id, Source::Local, &[text]);
        }
        b
    }

    fn texts(s: &Store) -> Vec<String> {
        let (a, e) = s.view_range();
        (a..e)
            .map(|i| s.view_line(i).unwrap().text.to_owned())
            .collect()
    }

    #[test]
    fn append_and_read_back() {
        let mut s = Store::new(0);
        let mut map = NameMap::default();
        s.append(&batch(&[("a.exe", "one"), ("b.exe", "two")]), &mut map);
        let l = s.view_line(1).unwrap();
        assert_eq!((l.seq, l.process, l.text), (1, "b.exe", "two"));
        assert_eq!(s.view_range(), (0, 2));
    }

    #[test]
    fn filter_applies_to_existing_and_new_lines() {
        let mut s = Store::new(0);
        let mut map = NameMap::default();
        s.append(
            &batch(&[("a.exe", "keep 1"), ("a.exe", "drop"), ("b.exe", "x")]),
            &mut map,
        );
        let g = s.generation();
        s.set_filter(Arc::new(FilterSet {
            include: Matcher::compile("keep; b.exe").unwrap(),
            ..Default::default()
        }));
        assert_ne!(s.generation(), g);
        assert_eq!(texts(&s), ["keep 1", "x"]);
        s.append(
            &batch(&[("c.exe", "keep 2"), ("c.exe", "nope")]),
            &mut NameMap::default(),
        );
        assert_eq!(texts(&s), ["keep 1", "x", "keep 2"]);
        s.set_filter(Arc::new(FilterSet::default()));
        assert_eq!(texts(&s).len(), 5);
    }

    #[test]
    fn parallel_rebuild_matches_serial_order() {
        let mut s = Store::new(usize::MAX);
        let mut map = NameMap::default();
        let owned: Vec<String> = (0..120_000).map(|i| format!("line {i}")).collect();
        let pairs: Vec<(&str, &str)> = owned.iter().map(|t| ("p.exe", t.as_str())).collect();
        s.append(&batch(&pairs), &mut map);
        s.set_filter(Arc::new(FilterSet {
            include: Matcher::compile("/7$/").unwrap(),
            ..Default::default()
        }));
        let got = texts(&s);
        assert_eq!(got.len(), 12_000);
        assert!(got.windows(2).all(|w| {
            let n = |s: &str| s[5..].parse::<u32>().unwrap();
            n(&w[0]) < n(&w[1])
        }));
    }

    #[test]
    fn eviction_drops_oldest_and_shifts_view() {
        let mut s = Store::new(0); // clamps to 4 chunks
        let mut map = NameMap::default();
        s.set_filter(Arc::new(FilterSet {
            exclude: Matcher::compile("odd").unwrap(),
            ..Default::default()
        }));
        let big = "x".repeat(200_000);
        for i in 0..40 {
            let tag = if i % 2 == 0 { "even" } else { "odd" };
            let t = format!("{tag} {i} {big}");
            s.append(&batch(&[("p.exe", &t)]), &mut map);
        }
        assert!(s.mem_bytes() <= s.limit());
        let (start, end) = s.view_range();
        assert!(
            start > 0,
            "view start advances when visible lines are evicted"
        );
        let first = s.view_line(start).unwrap();
        assert!(first.text.starts_with("even"));
        assert!(s.view_line(start - 1).is_none());
        assert!(s.view_line(end - 1).unwrap().text.starts_with("even 38"));
    }

    #[test]
    fn empty_line_after_an_exactly_full_chunk_is_readable() {
        let mut s = Store::new(0);
        let full = "x".repeat(MAX_LINE);
        let mut lines = vec![("p.exe", full.as_str()); CHUNK / MAX_LINE];
        lines.push(("p.exe", ""));
        s.append(&batch(&lines), &mut NameMap::default());
        let (_, end) = s.view_range();
        assert_eq!(s.view_line(end - 1).unwrap().text, "");
    }

    #[test]
    fn clear_resets_numbering_and_keeps_names() {
        let mut s = Store::new(0);
        let mut map = NameMap::default();
        s.append(&batch(&[("a.exe", "1")]), &mut map);
        s.clear();
        assert_eq!(s.view_range(), (0, 0));
        // Same producer keeps using its ids after a clear.
        let mut b = LineBatch::default();
        b.push_line(5, 1, 1, Source::Local, &["after"]);
        s.append(&b, &mut map);
        let l = s.view_line(0).unwrap();
        assert_eq!((l.seq, l.process, l.text), (0, "a.exe", "after"));
    }
}
