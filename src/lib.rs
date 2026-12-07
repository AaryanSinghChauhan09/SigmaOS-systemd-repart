// SPDX-License-Identifier: GPL-3.0-or-later
//! SigmaOS-systemd-repart: systemd repart component model.
//!
//! repart(1)-style disk image partitioning: .repart definition
//! parsing, GPT layout computation, and GPT header/entry writing.

pub mod definition;
pub mod gpt;
pub use definition::{
    layout, load_definition, parse_definitions, parse_size, to_gpt, LayoutEntry, PartitionDef,
    RepartError, SizeSpec, FIRST_USABLE,
};
pub use gpt::{crc32, write_gpt, GptPartition, Guid};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modules_exported() {
        let text = "[Partition]\nType=root\nSize=512M\n";
        let defs = parse_definitions(text).unwrap();
        assert_eq!(defs.len(), 1);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
