//! Minimal GPT (GUID Partition Table) writer for disk images.
//!
//! Writes the protective MBR, primary header + entries, and the backup
//! header + entries — enough for `fdisk`/`parted`/`lsblk` to read the
//! result. CRC-32 (ISO 3309 / zlib polynomial) is implemented locally
//! since GPT requires it and no crc crate is in the dependency set.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

const SECTOR: u64 = 512;
const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const HEADER_SIZE: u32 = 92;
const ENTRY_SIZE: u32 = 128;
const ENTRY_COUNT: u32 = 128;
/// LBA of first usable sector (primary entries occupy LBAs 2..34).
const FIRST_USABLE_LBA: u64 = 34;
/// Backup entries occupy the 32 sectors before the last LBA.
const BACKUP_ENTRY_SECTORS: u64 = 32;

/// CRC-32 (ISO 3309, reflected polynomial 0xEDB88320) as required by
/// the GPT spec — the same checksum `sgdisk`/`parted` compute.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A 16-byte GUID in GPT on-disk (little-endian) form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    /// Parse "XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX".
    pub fn parse(s: &str) -> Option<Guid> {
        let hex: String = s.chars().filter(|c| *c != '-').collect();
        if hex.len() != 32 {
            return None;
        }
        let mut b = [0u8; 16];
        for i in 0..16 {
            b[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
        }
        // GPT stores the first three fields little-endian.
        b.swap(0, 3);
        b.swap(1, 2);
        b.swap(4, 5);
        b.swap(6, 7);
        Some(Guid(b))
    }

    /// Deterministic GUID derived from a seed string (FNV-1a).
    pub fn from_seed(seed: &str) -> Guid {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in seed.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let mut g = [0u8; 16];
        g[..8].copy_from_slice(&h.to_le_bytes());
        // Set version/variant bits to look like a valid random GUID.
        g[6] = (g[6] & 0x0f) | 0x40;
        g[8] = (g[8] & 0x3f) | 0x80;
        Guid(g)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// Well-known GPT partition type GUIDs.
pub mod types {
    pub const EFI_SYSTEM: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
    pub const LINUX_FILESYSTEM: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";
    pub const LINUX_SWAP: &str = "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F";
    pub const LINUX_RAID: &str = "A19D880F-05FC-4D3B-A006-743F0F84911E";
    pub const LINUX_LUKS: &str = "CA7D7CCB-63ED-4C53-861C-1742536059CC";
    /// Microsoft basic data — fallback for unknown types.
    pub const MS_BASIC: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
    /// systemd-boot XBOOTLDR partition.
    pub const XBOOTLDR: &str = "BC13C2FF-59E6-4262-A352-B275FD6F7172";
}

/// One partition entry to write.
#[derive(Debug, Clone)]
pub struct GptPartition {
    /// First LBA (inclusive).
    pub first_lba: u64,
    /// Last LBA (inclusive).
    pub last_lba: u64,
    /// Partition type GUID.
    pub type_guid: Guid,
    /// Unique partition GUID.
    pub unique_guid: Guid,
    /// Partition name (UTF-16LE, max 72 bytes).
    pub name: String,
    /// GPT attribute bits.
    pub attributes: u64,
}

fn utf16le_trunc(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for c in s.encode_utf16().take(36) {
        out.extend_from_slice(&c.to_le_bytes());
    }
    out.resize(72, 0);
    out
}

fn encode_entry(p: &GptPartition, e: &mut [u8]) {
    e[0..16].copy_from_slice(p.type_guid.as_bytes());
    e[16..32].copy_from_slice(p.unique_guid.as_bytes());
    e[32..40].copy_from_slice(&p.first_lba.to_le_bytes());
    e[40..48].copy_from_slice(&p.last_lba.to_le_bytes());
    e[48..56].copy_from_slice(&p.attributes.to_le_bytes());
    let name = utf16le_trunc(&p.name);
    e[56..56 + name.len()].copy_from_slice(&name);
}

/// Write GPT structures into `path`, growing the file as needed.
/// Returns the number of partitions written.
pub fn write_gpt(path: &Path, disk_guid: Guid, parts: &[GptPartition]) -> io::Result<usize> {
    assert!(parts.len() <= ENTRY_COUNT as usize, "too many partitions");
    let mut f = OpenOptions::new().read(true).write(true).open(path)?;

    // Minimum image: primary overhead (34 sectors) + backup overhead
    // (33 sectors). Grow the file if smaller.
    let min_len = (FIRST_USABLE_LBA + BACKUP_ENTRY_SECTORS + 1) * SECTOR;
    if f.metadata()?.len() < min_len {
        f.set_len(min_len)?;
    }
    let total_sectors = f.metadata()?.len().div_ceil(SECTOR);
    let last_lba = total_sectors - 1;
    // Backup entries occupy the 32 sectors ending at last_lba - 1.
    let backup_entries_lba = last_lba - BACKUP_ENTRY_SECTORS;
    // Last usable sector precedes the backup entries area.
    let last_usable_lba = backup_entries_lba - 1;

    // --- Protective MBR at LBA 0 ---
    let mut mbr = [0u8; SECTOR as usize];
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    // Entry 1: type 0xEE (protective), start LBA 1, size = whole disk.
    let e = &mut mbr[446..462];
    e[4] = 0xEE;
    e[8..12].copy_from_slice(&1u32.to_le_bytes());
    e[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&mbr)?;

    // --- Partition entries image (128 * 128 bytes = 32 sectors) ---
    let mut entries_img = vec![0u8; (ENTRY_SIZE * ENTRY_COUNT) as usize];
    for (i, p) in parts.iter().enumerate() {
        let off = i * ENTRY_SIZE as usize;
        encode_entry(p, &mut entries_img[off..off + ENTRY_SIZE as usize]);
    }
    let entries_crc = crc32(&entries_img);

    f.seek(SeekFrom::Start(2 * SECTOR))?;
    f.write_all(&entries_img)?;
    f.seek(SeekFrom::Start(backup_entries_lba * SECTOR))?;
    f.write_all(&entries_img)?;

    // --- GPT headers ---
    let write_header =
        |f: &mut File, lba: u64, alternate: u64, entries_lba: u64| -> io::Result<()> {
            let mut h = [0u8; SECTOR as usize];
            h[0..8].copy_from_slice(GPT_SIGNATURE);
            h[10..12].copy_from_slice(&1u16.to_le_bytes()); // major version
            h[12..16].copy_from_slice(&HEADER_SIZE.to_le_bytes());
            h[24..32].copy_from_slice(&lba.to_le_bytes());
            h[32..40].copy_from_slice(&alternate.to_le_bytes());
            h[40..48].copy_from_slice(&FIRST_USABLE_LBA.to_le_bytes());
            h[48..56].copy_from_slice(&last_usable_lba.to_le_bytes());
            h[56..72].copy_from_slice(disk_guid.as_bytes());
            h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
            h[80..84].copy_from_slice(&ENTRY_COUNT.to_le_bytes());
            h[84..88].copy_from_slice(&ENTRY_SIZE.to_le_bytes());
            h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
            // Header CRC covers the first 92 bytes with the CRC field zeroed.
            let crc = crc32(&h[..HEADER_SIZE as usize]);
            h[16..20].copy_from_slice(&crc.to_le_bytes());
            f.seek(SeekFrom::Start(lba * SECTOR))?;
            f.write_all(&h)
        };
    write_header(&mut f, 1, last_lba, 2)?;
    write_header(&mut f, last_lba, 1, backup_entries_lba)?;

    Ok(parts.len())
}
