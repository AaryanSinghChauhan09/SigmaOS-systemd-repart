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

use systemd_repart::{layout, load_definition, to_gpt, write_gpt, Guid, PartitionDef};

fn fail(msg: impl std::fmt::Display) -> ExitCode {
    eprintln!("sigmaos-systemd-repart: {msg}");
    ExitCode::FAILURE
}

fn usage() -> ! {
    eprintln!(
        "usage: sigmaos-systemd-repart <command>\n\
         \n\
         commands:\n\
         \x20 parse <file>                          dump parsed partition defs\n\
         \x20 defs <file|dir>...                     list partition definitions\n\
         \x20 grow <image> --definitions <file|dir>...   partition + write GPT\n\
         \x20 plan <image> --definitions <file|dir>...   dry-run layout\n\
         \x20 layout <image> --definitions <file|dir>... alias for plan"
    );
    std::process::exit(2);
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        usage();
    }
    let Some(cmd) = args.first().map(String::as_str) else {
        usage()
    };
    match cmd {
        "grow" | "plan" | "layout" => {
            let mut rest = vec![if cmd == "layout" {
                "plan".to_string()
            } else {
                cmd.to_string()
            }];
            rest.extend(args[1..].iter().cloned());
            repart_cmd(&rest)
        }
        "parse" => {
            let Some(f) = args.get(1) else { usage() };
            match load_definition(std::path::Path::new(f)) {
                Ok(defs) => {
                    for d in &defs {
                        println!(
                            "{}\t{}\t{}\tgpt={}\tattrs={:#x}",
                            d.ptype,
                            d.gpt_name(),
                            size_str(&d.size),
                            d.type_guid_str(),
                            d.attributes()
                        );
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => fail(e.to_string()),
            }
        }
        "defs" => {
            // defs <file|dir>... without image arg: just list defs.
            let defs = match collect_defs(&args[1..]) {
                Ok(d) => d,
                Err(c) => return c,
            };
            for d in &defs {
                println!("{}\t{}\t{}", d.ptype, d.gpt_name(), size_str(&d.size));
            }
            ExitCode::SUCCESS
        }
        _ => usage(),
    }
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

fn size_str(spec: &systemd_repart::SizeSpec) -> String {
    use systemd_repart::SizeSpec::*;
    match spec {
        Fix(n) => human(*n),
        Range { min, max } => match max {
            Some(mx) => format!("{}..{}", human(*min), human(*mx)),
            None => format!("{}+", human(*min)),
        },
        Grow { min } => format!("grow({}..)", human(*min)),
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
