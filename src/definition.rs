//! `.repart` definition parsing and disk-image layout.
//!
//! repart definition files are INI-style: repeated `[Partition]`
//! sections with `Key=Value` fields. Supported fields:
//! `Type`, `Label`, `Format`, `MinSize`, `MaxSize`, `FixSize`,
//! `GrowSize`, `Offset`. Sizes accept `K`/`M`/`G`/`T` binary suffixes.

use std::fmt;
use std::path::Path;

use crate::gpt::{types, GptPartition, Guid};

/// Alignment repart uses for partition starts/sizes (1 MiB).
pub const ALIGN: u64 = 1024 * 1024;

/// Errors parsing definitions or computing a layout.
#[derive(Debug)]
pub enum RepartError {
    Io(std::io::Error),
    /// Bad size value.
    BadSize(String),
    /// Unknown `Type=` value.
    BadType(String),
    /// Conflicting size fields on one partition.
    BadSizeCombo(String),
    /// A `[Partition]` section has no size at all.
    NoSize(String),
    /// Layout does not fit the image.
    TooSmall {
        needed: u64,
        have: u64,
    },
    /// Duplicate section type where only one is allowed.
    Malformed(String),
}

impl fmt::Display for RepartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RepartError::Io(e) => write!(f, "i/o error: {e}"),
            RepartError::BadSize(s) => write!(f, "bad size: {s:?}"),
            RepartError::BadType(t) => write!(f, "unknown partition type: {t:?}"),
            RepartError::BadSizeCombo(m) => write!(f, "bad size combination on {m:?}"),
            RepartError::NoSize(m) => write!(f, "partition {m:?} has no size"),
            RepartError::TooSmall { needed, have } => {
                write!(f, "layout needs {needed} bytes, image has {have}")
            }
            RepartError::Malformed(m) => write!(f, "malformed definition: {m}"),
        }
    }
}
impl std::error::Error for RepartError {}
impl From<std::io::Error> for RepartError {
    fn from(e: std::io::Error) -> Self {
        RepartError::Io(e)
    }
}

/// Size constraint for one partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeSpec {
    /// Exactly this many bytes.
    Fix(u64),
    /// At least MinSize, at most MaxSize (grow to fill if possible).
    Range { min: u64, max: Option<u64> },
    /// Grow to consume all remaining space (share with other growers).
    Grow { min: u64 },
}

impl SizeSpec {
    /// Minimum bytes this partition requires.
    pub fn min_bytes(&self) -> u64 {
        match *self {
            SizeSpec::Fix(n) => n,
            SizeSpec::Range { min, .. } => min,
            SizeSpec::Grow { min } => min,
        }
    }
}

/// A `[Partition]` section from a repart definition.
#[derive(Debug, Clone)]
pub struct PartitionDef {
    /// `Type=` — esp/root/swap/raid/luks/linux/none.
    pub ptype: String,
    pub label: Option<String>,
    pub format: Option<String>,
    pub size: SizeSpec,
    /// Optional explicit offset in bytes.
    pub offset: Option<u64>,
}

impl PartitionDef {
    /// GPT type GUID string for this partition's `Type`.
    pub fn type_guid_str(&self) -> &'static str {
        match self.ptype.as_str() {
            "esp" => types::EFI_SYSTEM,
            "swap" => types::LINUX_SWAP,
            "raid" => types::LINUX_RAID,
            "luks" => types::LINUX_LUKS,
            "root" | "linux" | "usr" | "home" | "srv" | "var" => types::LINUX_FILESYSTEM,
            "xbootldr" => types::XBOOTLDR,
            _ => types::MS_BASIC,
        }
    }

    /// GPT attribute bits — ESP gets the "required" bit per spec.
    pub fn attributes(&self) -> u64 {
        if self.ptype == "esp" {
            1 << 0 // partition is required for platform to function
        } else {
            0
        }
    }

    /// Display name for the GPT entry.
    pub fn gpt_name(&self) -> String {
        self.label.clone().unwrap_or_else(|| self.ptype.clone())
    }
}

/// Parse a size value: `123`, `123K`, `4M`, `20G`, `1T` (binary units).
pub fn parse_size(s: &str) -> Result<u64, RepartError> {
    let s = s.trim();
    let (num, mult) = if let Some(rest) = s.strip_suffix(['K', 'k']) {
        (rest, 1u64 << 10)
    } else if let Some(rest) = s.strip_suffix(['M', 'm']) {
        (rest, 1u64 << 20)
    } else if let Some(rest) = s.strip_suffix(['G', 'g']) {
        (rest, 1u64 << 30)
    } else if let Some(rest) = s.strip_suffix(['T', 't']) {
        (rest, 1u64 << 40)
    } else {
        (s, 1u64)
    };
    let n: u64 = num
        .trim()
        .parse()
        .map_err(|_| RepartError::BadSize(s.to_string()))?;
    n.checked_mul(mult)
        .ok_or_else(|| RepartError::BadSize(s.to_string()))
}

/// Parse one or more `.repart` definition files (or stdin text via
/// [`parse_definitions`]). Each `[Partition]` section yields a
/// [`PartitionDef`]; other sections are rejected.
pub fn parse_definitions(text: &str) -> Result<Vec<PartitionDef>, RepartError> {
    let mut parts = Vec::new();
    let mut cur: Option<PartitionDef> = None;
    let mut have_size = false;

    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            if let Some(p) = cur.take() {
                if !have_size {
                    return Err(RepartError::NoSize(p.gpt_name()));
                }
                parts.push(p);
            }
            have_size = false;
            let name = line.trim_start_matches('[').trim_end_matches(']');
            if name != "Partition" {
                return Err(RepartError::Malformed(format!(
                    "line {}: unsupported section [{name}]",
                    lineno + 1
                )));
            }
            cur = Some(PartitionDef {
                ptype: "linux".into(),
                label: None,
                format: None,
                size: SizeSpec::Fix(0), // placeholder, replaced below
                offset: None,
            });
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(RepartError::Malformed(format!(
                "line {}: expected Key=Value, got {line:?}",
                lineno + 1
            )));
        };
        let p = cur.as_mut().ok_or_else(|| {
            RepartError::Malformed(format!("line {}: key outside section", lineno + 1))
        })?;
        let value = value.trim().trim_matches('"');
        match key.trim() {
            "Type" => {
                let t = value.to_ascii_lowercase();
                match t.as_str() {
                    "esp" | "root" | "swap" | "raid" | "luks" | "linux" | "usr" | "home"
                    | "srv" | "var" | "none" | "xbootldr" => p.ptype = t,
                    _ => return Err(RepartError::BadType(value.to_string())),
                }
            }
            "Label" | "Name" => p.label = Some(value.to_string()),
            "Format" => p.format = Some(value.to_string()),
            "MinSize" => {
                let min = parse_size(value)?;
                p.size = match p.size {
                    SizeSpec::Fix(0) => SizeSpec::Range { min, max: None },
                    SizeSpec::Range { max, .. } => SizeSpec::Range { min, max },
                    SizeSpec::Grow { .. } => SizeSpec::Grow { min },
                    _ => return Err(RepartError::BadSizeCombo(p.gpt_name())),
                };
                have_size = true;
            }
            "MaxSize" => {
                let max = parse_size(value)?;
                p.size = match p.size {
                    SizeSpec::Range { min, .. } => SizeSpec::Range {
                        min,
                        max: Some(max),
                    },
                    SizeSpec::Fix(0) => SizeSpec::Range {
                        min: 0,
                        max: Some(max),
                    },
                    _ => return Err(RepartError::BadSizeCombo(p.gpt_name())),
                };
                have_size = true;
            }
            "FixSize" | "Size" => {
                let n = parse_size(value)?;
                p.size = SizeSpec::Fix(n);
                have_size = true;
            }
            "GrowSize" => {
                let min = parse_size(value)?;
                p.size = match p.size {
                    SizeSpec::Fix(0) => SizeSpec::Grow { min },
                    SizeSpec::Range { min: m, .. } => SizeSpec::Grow { min: m.max(min) },
                    _ => return Err(RepartError::BadSizeCombo(p.gpt_name())),
                };
                have_size = true;
            }
            "Offset" => p.offset = Some(parse_size(value)?),
            _ => {} // unknown keys tolerated (repart ignores e.g. CopyFiles)
        }
    }
    if let Some(p) = cur.take() {
        if !have_size {
            return Err(RepartError::NoSize(p.gpt_name()));
        }
        parts.push(p);
    }
    Ok(parts)
}

/// Load and parse a `.repart` definition file.
pub fn load_definition(path: &Path) -> Result<Vec<PartitionDef>, RepartError> {
    parse_definitions(&std::fs::read_to_string(path)?)
}

/// One partition with resolved byte offsets/sizes.
#[derive(Debug, Clone)]
pub struct LayoutEntry {
    pub def: PartitionDef,
    /// Offset in bytes (aligned).
    pub offset: u64,
    /// Size in bytes.
    pub size: u64,
}

/// Compute byte layout for `defs` inside an image of `image_bytes`.
/// Partitions are placed in order at 1 MiB-aligned offsets starting at
/// [`FIRST_USABLE`]. `Grow` partitions share leftover space equally.
/// Returns entries; caller converts to LBAs for GPT.
/// First partition offset: 1 MiB, safely past the primary GPT area.
pub const FIRST_USABLE: u64 = ALIGN;

pub fn layout(defs: &[PartitionDef], image_bytes: u64) -> Result<Vec<LayoutEntry>, RepartError> {
    let align = |n: u64| n.div_ceil(ALIGN) * ALIGN;

    // Pass 1: fixed sizes; count growers.
    let mut fixed_total = FIRST_USABLE;
    let mut grow_min_total = 0u64;
    let mut grow_count = 0u64;
    for d in defs {
        match d.size {
            SizeSpec::Fix(n) => fixed_total = fixed_total.saturating_add(align(n.max(ALIGN))),
            SizeSpec::Range { min, .. } => {
                fixed_total = fixed_total.saturating_add(align(min.max(ALIGN)));
            }
            SizeSpec::Grow { min } => {
                grow_min_total = grow_min_total.saturating_add(align(min.max(ALIGN)));
                grow_count += 1;
            }
        }
    }

    // Every partition's minimum must fit, reserving GPT tail room.
    const GPT_TAIL: u64 = 64 * 512;
    if fixed_total + grow_min_total + GPT_TAIL > image_bytes {
        return Err(RepartError::TooSmall {
            needed: fixed_total + grow_min_total + GPT_TAIL,
            have: image_bytes,
        });
    }

    // Grow partitions split all space not used by fixed partitions,
    // reserving tail room for the backup GPT header + entries.
    let grow_pool = image_bytes.saturating_sub(fixed_total + GPT_TAIL);
    let grow_each = grow_pool.checked_div(grow_count).map(align).unwrap_or(0);
    // Each grower's share must still meet its own minimum.
    for d in defs {
        if let SizeSpec::Grow { min } = d.size {
            if grow_count > 0 && grow_each < align(min.max(ALIGN)) {
                return Err(RepartError::TooSmall {
                    needed: fixed_total + grow_min_total,
                    have: image_bytes,
                });
            }
        }
    }

    // Pass 2: assign offsets/sizes.
    let mut cursor = FIRST_USABLE;
    let mut entries = Vec::new();
    for d in defs {
        let start = match d.offset {
            Some(off) => align(off),
            None => cursor,
        };
        let size = match d.size {
            SizeSpec::Fix(n) => align(n.max(ALIGN)),
            SizeSpec::Range { min, max } => {
                // Range partitions take their minimum unless a Grow
                // partition absorbs the rest — keep it simple: min size.
                let _ = max;
                align(min.max(ALIGN))
            }
            // The pass-1 check guarantees grow_each >= every grower's min.
            SizeSpec::Grow { .. } => grow_each,
        };
        entries.push(LayoutEntry {
            def: d.clone(),
            offset: start,
            size,
        });
        cursor = start.saturating_add(size);
    }
    Ok(entries)
}

/// Convert a [`LayoutEntry`] list to GPT partitions (512-byte LBAs).
pub fn to_gpt(entries: &[LayoutEntry], disk_seed: &str) -> Vec<GptPartition> {
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let first = e.offset / 512;
            let last = (e.offset + e.size - 1) / 512;
            GptPartition {
                first_lba: first,
                last_lba: last,
                type_guid: Guid::parse(e.def.type_guid_str())
                    .unwrap_or_else(|| Guid::from_seed("ms-basic")),
                unique_guid: Guid::from_seed(&format!("{disk_seed}:{i}")),
                name: e.def.gpt_name(),
                attributes: e.def.attributes(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_size_suffixes_aaa() {
        // Arrange / Act / Assert
        assert_eq!(parse_size("512").unwrap(), 512);
        assert_eq!(parse_size("1K").unwrap(), 1024);
        assert_eq!(parse_size("4M").unwrap(), 4 << 20);
        assert_eq!(parse_size("2G").unwrap(), 2 << 30);
        assert_eq!(parse_size("1T").unwrap(), 1 << 40);
        assert!(parse_size("abc").is_err());
    }

    #[test]
    fn parse_partitions_aaa() {
        // Arrange
        let text = "\
# comment
[Partition]
Type=esp
Label=ESP
Format=vfat
FixSize=512M

[Partition]
Type=root
Label=rootfs
Format=ext4
MinSize=2G
GrowSize=1G
";
        // Act
        let defs = parse_definitions(text).unwrap();
        // Assert
        assert_eq!(defs.len(), 2);
        assert_eq!(defs[0].ptype, "esp");
        assert_eq!(defs[0].size, SizeSpec::Fix(512 << 20));
        assert_eq!(defs[1].ptype, "root");
        assert_eq!(defs[1].size, SizeSpec::Grow { min: 2 << 30 }); // max(MinSize, GrowSize)
    }

    #[test]
    fn parse_rejects_bad_type_aaa() {
        // Arrange / Act / Assert
        let r = parse_definitions("[Partition]\nType=bogus\nFixSize=1M\n");
        assert!(matches!(r, Err(RepartError::BadType(_))));
    }

    #[test]
    fn parse_rejects_missing_size_aaa() {
        // Arrange / Act / Assert
        let r = parse_definitions("[Partition]\nType=root\n");
        assert!(matches!(r, Err(RepartError::NoSize(_))));
    }

    #[test]
    fn layout_aligns_and_places_aaa() {
        // Arrange
        let defs = parse_definitions(
            "[Partition]\nType=esp\nFixSize=100M\n\n[Partition]\nType=root\nGrowSize=1M\n",
        )
        .unwrap();
        let img = 256u64 << 20;
        // Act
        let layout = layout(&defs, img).unwrap();
        // Assert
        assert_eq!(layout.len(), 2);
        assert_eq!(layout[0].offset % ALIGN, 0);
        assert_eq!(layout[0].offset, FIRST_USABLE);
        assert!(layout[0].size >= 100u64 << 20);
        assert_eq!(layout[1].offset, layout[0].offset + layout[0].size);
        // Grow partition absorbs remainder up to image end minus GPT tail.
        assert!(layout[1].size > 0);
    }

    #[test]
    fn layout_too_small_errors_aaa() {
        // Arrange
        let defs = parse_definitions("[Partition]\nType=root\nFixSize=1G\n").unwrap();
        // Act / Assert
        assert!(matches!(
            layout(&defs, 100u64 << 20),
            Err(RepartError::TooSmall { .. })
        ));
    }

    #[test]
    fn to_gpt_maps_types_aaa() {
        // Arrange
        let defs = parse_definitions(
            "[Partition]\nType=esp\nLabel=EFI\nFixSize=512M\n\n[Partition]\nType=luks\nFixSize=1G\n",
        )
        .unwrap();
        let l = layout(&defs, 4u64 << 30).unwrap();
        // Act
        let gpt = to_gpt(&l, "seed");
        // Assert
        assert_eq!(gpt.len(), 2);
        assert_eq!(
            Guid::parse("C12A7328-F81F-11D2-BA4B-00A0C93EC93B").unwrap(),
            gpt[0].type_guid
        );
        assert_eq!(gpt[0].attributes, 1);
        assert_eq!(gpt[1].name, "luks");
    }
}
