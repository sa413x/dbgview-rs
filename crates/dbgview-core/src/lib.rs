//! Capture engine for dbgview-rs.
//!
//! Pipeline: capture threads ([`capture`], [`kernel`]) push raw batches into the
//! [`ingest`] thread, which decodes text, assembles lines and hands them to a
//! [`ingest::Sink`] (the GUI [`store::Store`], stdout, a log file).
#![cfg(windows)]

pub mod capture;
pub mod dbgv;
pub mod etw;
pub mod filter;
mod hash;
pub mod ingest;
pub mod kdebug;
pub mod kernel;
pub mod logfile;
pub mod procs;
pub mod store;
pub mod text;
pub mod time;
pub mod win;
