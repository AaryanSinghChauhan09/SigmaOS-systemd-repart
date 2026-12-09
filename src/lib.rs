//! systemd-repart — `.repart` definition parsing, GPT image writing,
//! and systemd-dissect/mount helpers, plus backend dispatch.
//!
//! `definition` parses repart INI definitions (Type/Label/Format/
//! MinSize/MaxSize/GrowSize/Offset) into a validated layout.
//! `gpt` writes protective-MBR + GPT header/entry tables with CRC32.
#![forbid(unsafe_code)]

pub mod definition;
pub mod gpt;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};

/// Locate a backend binary on PATH or in sbin dirs.
pub fn find_backend(name: &str) -> Option<String> {
    let mut cands = vec![name.to_string()];
    for d in [
        "/usr/sbin",
        "/sbin",
        "/usr/bin",
        "/usr/local/sbin",
        "/usr/local/bin",
    ] {
        cands.push(format!("{d}/{name}"));
    }
    cands.into_iter().find(|c| PathBuf::from(c).exists())
}

/// Run backend with args.
pub fn run_backend(name: &str, args: &[OsString]) -> std::io::Result<Option<ExitStatus>> {
    match find_backend(name) {
        Some(b) => Ok(Some(Command::new(b).args(args).status()?)),
        None => Ok(None),
    }
}
