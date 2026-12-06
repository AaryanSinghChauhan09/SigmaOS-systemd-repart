//! SigmaOS-systemd-repart — CLI over the persistent repart store.
//!
//! Commands:
//!   repart add <id> <name> [kind] [detail]
//!   repart list
//!   event add <id> <subject> [detail] [timestamp]
//!   event list
//!   stats
//!
//! Store location: `--store PATH`, `$SIGMAOS_SYSTEMD_REPART_STORE`, else
//! `$XDG_STATE_HOME/sigmaos/systemd-repart.db`.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use systemd_repart::{
    layout, load_definition, to_gpt, write_gpt, Event, Guid, PartitionDef, Repart, SystemdRepart,
};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-systemd-repart: {msg}");
    ExitCode::FAILURE
}

fn usage() -> ! {
    eprintln!(
        "usage: sigmaos-systemd-repart [--store PATH] <command>\n\
         \n\
         commands:\n\
         \x20 repart add <id> <name> [kind] [detail]\n\
         \x20 repart list\n\
         \x20 event add <id> <subject> [detail] [timestamp]\n\
         \x20 event list\n\
         \x20 stats\n\
         \x20 grow <image> --definitions <file|dir>...   partition + write GPT\n\
         \x20 plan <image> --definitions <file|dir>...   dry-run layout"
    );
    std::process::exit(2);
}

fn store_path(args: &[String]) -> Result<(PathBuf, Vec<String>), ExitCode> {
    let mut path = std::env::var("SIGMAOS_SYSTEMD_REPART_STORE")
        .map(PathBuf::from)
        .ok()
        .or_else(|| {
            std::env::var("XDG_STATE_HOME")
                .ok()
                .map(|d| PathBuf::from(d).join("sigmaos/systemd-repart.db"))
        })
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".local/state/sigmaos/systemd-repart.db"))
        })
        .unwrap_or_else(|| PathBuf::from("systemd-repart.db"));
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--store" {
            match it.next() {
                Some(p) => path = PathBuf::from(p),
                None => return Err(fail("--store requires a path")),
            }
        } else {
            rest.push(a.clone());
        }
    }
    Ok((path, rest))
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage();
    }
    let (path, rest) = match store_path(&args) {
        Ok(v) => v,
        Err(code) => return code,
    };
    // grow/plan operate on disk images directly, not the store.
    if matches!(rest.first().map(String::as_str), Some("grow" | "plan")) {
        return repart_cmd(&rest);
    }
    let mut store = match SystemdRepart::load_from(&path) {
        Ok(s) => s,
        Err(e) => return fail(format!("cannot load {}: {e}", path.display())),
    };
    let (cmd, rest) = match rest.split_first() {
        Some((c, sub)) => (c.as_str(), sub),
        None => usage(),
    };

    let mut dirty = false;
    match cmd {
        "repart" => match rest.first().map(String::as_str) {
            Some("add") => {
                let (id, name) = match (rest.get(1), rest.get(2)) {
                    (Some(i), Some(n)) => (i.clone(), n.clone()),
                    _ => usage(),
                };
                let kind = rest.get(3).cloned().unwrap_or_else(|| "default".into());
                let detail = rest.get(4).cloned().unwrap_or_default();
                match store.add_repart(Repart {
                    id,
                    name,
                    kind,
                    detail,
                }) {
                    Ok(()) => dirty = true,
                    Err(e) => return fail(e),
                }
            }
            Some("list") => {
                for it in store.reparts() {
                    println!("{}\t{}\t{}\t{}", it.id, it.name, it.kind, it.detail);
                }
            }
            _ => usage(),
        },
        "event" => match rest.first().map(String::as_str) {
            Some("add") => {
                let (id, subject) = match (rest.get(1), rest.get(2)) {
                    (Some(i), Some(s)) => (i.clone(), s.clone()),
                    _ => usage(),
                };
                let detail = rest.get(3).cloned().unwrap_or_default();
                let timestamp = match rest.get(4) {
                    Some(t) => match t.parse::<u64>() {
                        Ok(v) => v,
                        Err(_) => return fail(format!("invalid timestamp: {t}")),
                    },
                    None => now(),
                };
                match store.add_event(Event {
                    id,
                    subject,
                    detail,
                    timestamp,
                }) {
                    Ok(()) => dirty = true,
                    Err(e) => return fail(e),
                }
            }
            Some("list") => {
                for e in store.events() {
                    println!("{}\t{}\t{}\t{}", e.id, e.subject, e.timestamp, e.detail);
                }
            }
            _ => usage(),
        },
        "stats" => {
            println!("reparts: {}", store.repart_count());
            println!("events: {}", store.event_count());
        }
        _ => usage(),
    }

    if dirty {
        if let Err(e) = store.save_to(&path) {
            return fail(format!("cannot save {}: {e}", path.display()));
        }
    }
    ExitCode::SUCCESS
}

/// Collect `.repart` definitions from file/dir arguments.
fn collect_defs(args: &[String]) -> Result<Vec<PartitionDef>, ExitCode> {
    let mut defs = Vec::new();
    let mut saw_source = false;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--definitions" {
            i += 1;
            let Some(src) = args.get(i) else {
                return Err(fail("--definitions requires a path"));
            };
            saw_source = true;
            let p = PathBuf::from(src);
            if p.is_dir() {
                let mut files: Vec<PathBuf> = std::fs::read_dir(&p)
                    .map_err(|e| fail(format!("cannot read {}: {e}", p.display())))?
                    .flatten()
                    .map(|e| e.path())
                    .filter(|f| f.extension().is_some_and(|x| x == "repart" || x == "conf"))
                    .collect();
                files.sort();
                for f in files {
                    match load_definition(&f) {
                        Ok(d) => defs.extend(d),
                        Err(e) => return Err(fail(format!("{}: {e}", f.display()))),
                    }
                }
            } else {
                match load_definition(&p) {
                    Ok(d) => defs.extend(d),
                    Err(e) => return Err(fail(format!("{}: {e}", p.display()))),
                }
            }
        }
        i += 1;
    }
    if !saw_source {
        return Err(fail("no --definitions given"));
    }
    if defs.is_empty() {
        return Err(fail("no [Partition] sections found"));
    }
    Ok(defs)
}

/// `grow`/`plan` subcommands: repart-style image partitioning.
fn repart_cmd(args: &[String]) -> ExitCode {
    let cmd = args[0].as_str();
    let Some(image) = args.get(1) else {
        eprintln!("usage: sigmaos-systemd-repart {cmd} <image> --definitions <file|dir>...");
        return ExitCode::from(2);
    };
    let image = PathBuf::from(image);
    let defs = match collect_defs(&args[2..]) {
        Ok(d) => d,
        Err(c) => return c,
    };
    // Image size: grow to fit the layout (repart grows sparse files).
    let min_image = systemd_repart::FIRST_USABLE + (64 << 20); // +64MiB slack
    let image_bytes = match std::fs::metadata(&image) {
        Ok(m) => m.len().max(min_image),
        Err(_) => min_image,
    };
    // Grow partitions need image space; if the current image is too
    // small, repart grows it — retry layout at the needed size.
    let mut entries = match layout(&defs, image_bytes) {
        Ok(e) => e,
        Err(systemd_repart::RepartError::TooSmall { needed, .. }) => {
            match layout(&defs, needed + (64 << 20)) {
                Ok(e) => e,
                Err(e) => return fail(e.to_string()),
            }
        }
        Err(e) => return fail(e.to_string()),
    };
    let needed = entries.iter().map(|e| e.offset + e.size).max().unwrap_or(0);
    let final_size = image_bytes.max(needed + (64 * 512));
    // Re-layout if the grown image changes grow-partition sizes.
    if final_size > image_bytes {
        if let Ok(e) = layout(&defs, final_size) {
            entries = e;
        }
    }

    if cmd == "plan" {
        println!("image: {} ({} bytes)", image.display(), final_size);
        for (i, e) in entries.iter().enumerate() {
            println!(
                "  {}. {:<8} {:<12} offset={:#x} size={} ({})",
                i + 1,
                e.def.ptype,
                e.def.gpt_name(),
                e.offset,
                e.size,
                human(e.size)
            );
        }
        return ExitCode::SUCCESS;
    }

    // grow: create/extend image, write GPT.
    if let Err(e) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&image)
        .and_then(|mut f| {
            use std::io::{Seek, SeekFrom};
            f.seek(SeekFrom::End(0))?;
            let cur = f.stream_position()?;
            if cur < final_size {
                f.set_len(final_size)?;
            }
            Ok(())
        })
    {
        return fail(format!("cannot size {}: {e}", image.display()));
    }
    let disk_guid = Guid::from_seed(&image.to_string_lossy());
    let gpt = to_gpt(&entries, &image.to_string_lossy());
    match write_gpt(&image, disk_guid, &gpt) {
        Ok(n) => {
            println!("wrote GPT with {n} partition(s) to {}", image.display());
            for e in &entries {
                println!(
                    "  {:<8} {:<12} offset={:#x} size={} ({})",
                    e.def.ptype,
                    e.def.gpt_name(),
                    e.offset,
                    e.size,
                    human(e.size)
                );
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(format!("cannot write GPT: {e}")),
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}
