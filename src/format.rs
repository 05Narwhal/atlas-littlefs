// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Constants, the tag layout, the CRC and the superblock fields of littlefs 2.x.
//!
//! Source: littlefs's published `SPEC.md` and `DESIGN.md`, and the images the reference
//! implementation makes (measured, see Disk Atlas's `y4-writers.md` "Changes during build").

use atlas_fs_core::error::{CorruptKind, Corruption, Error, Location};

pub(crate) const STRUCTURE: &str = "littlefs";

/// The magic string at byte 8 of a superblock pair's blocks.
pub(crate) const MAGIC: &[u8; 8] = b"littlefs";
/// A null block pointer.
pub(crate) const NULL_BLOCK: u32 = 0xffff_ffff;
/// The id of tags that belong to the pair and not to an entry.
pub(crate) const ID_NONE: u16 = 0x3ff;
/// A tag size meaning "deleted".
pub(crate) const SIZE_DELETED: u32 = 0x3ff;
/// The longest name any littlefs volume stores.
pub const MAX_NAME_LEN: u32 = 255;
/// The longest user attribute any littlefs volume stores.
pub const MAX_ATTR_LEN: u32 = 1022;
/// The largest file size littlefs 2 allows.
pub const MAX_FILE_SIZE: u32 = 0x7fff_ffff;
/// Smallest block size a CTZ list can use (`DESIGN.md`: 104 bytes for 32-bit sizes).
pub const MIN_BLOCK_SIZE: u32 = 104;
/// Largest block size accepted.
pub const MAX_BLOCK_SIZE: u32 = 1 << 24;

// Tag types (`type3`), see SPEC.md.
pub(crate) const T_NAME_SUPERBLOCK: u16 = 0x0ff;
pub(crate) const T_CREATE: u16 = 0x401;
pub(crate) const T_DELETE: u16 = 0x4ff;
pub(crate) const T_DIRSTRUCT: u16 = 0x200;
pub(crate) const T_INLINESTRUCT: u16 = 0x201;
pub(crate) const T_CTZSTRUCT: u16 = 0x202;
pub(crate) const T_MOVESTATE: u16 = 0x7ff;
pub(crate) const T_FCRC: u16 = 0x5ff;

/// File types of a name tag.
pub(crate) const F_REG: u8 = 0x01;
pub(crate) const F_DIR: u8 = 0x02;

/// One 32-bit tag after the XOR with its predecessor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tag(pub u32);

// The masks keep every field inside the type it is returned as.
#[allow(clippy::cast_possible_truncation)]
impl Tag {
    /// True when the valid bit is clear (the tag belongs to a written commit).
    pub fn is_valid(self) -> bool {
        self.0 >> 31 == 0
    }
    pub fn type1(self) -> u16 {
        ((self.0 >> 28) & 0x7) as u16
    }
    pub fn type3(self) -> u16 {
        ((self.0 >> 20) & 0x7ff) as u16
    }
    pub fn chunk(self) -> u8 {
        ((self.0 >> 20) & 0xff) as u8
    }
    pub fn id(self) -> u16 {
        ((self.0 >> 10) & 0x3ff) as u16
    }
    pub fn size(self) -> u32 {
        self.0 & 0x3ff
    }
    /// The bytes of data that follow the tag (none for a deleted tag).
    pub fn data_len(self) -> usize {
        if self.size() == SIZE_DELETED {
            0
        } else {
            self.size() as usize
        }
    }
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::cast_possible_truncation
)]
const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static TABLE: [u32; 256] = make_table();

/// The CRC-32 of littlefs (polynomial `0x04c11db7`, reflected, initial value `0xffffffff`, no final
/// XOR): feed `state` back to continue; start from `0xffff_ffff`.
#[allow(clippy::arithmetic_side_effects, clippy::cast_possible_truncation)]
pub fn crc32_update(state: u32, data: &[u8]) -> u32 {
    let mut c = state;
    for &b in data {
        let index = usize::from((c & 0xff) as u8 ^ b);
        c = TABLE.get(index).copied().unwrap_or(0) ^ (c >> 8);
    }
    c
}

/// The format-time settings of a volume (the superblock's inline struct).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// `major << 16 | minor`: 0x0002_0000 or 0x0002_0001.
    pub version: u32,
    /// Bytes in one block.
    pub block_size: u32,
    /// Blocks in the volume.
    pub block_count: u32,
    /// The longest name the volume allows, in bytes.
    pub name_max: u32,
    /// The largest file the volume allows, in bytes.
    pub file_max: u32,
    /// The longest user attribute the volume allows, in bytes.
    pub attr_max: u32,
}

impl Geometry {
    /// Validates the fields of a superblock.
    pub(crate) fn check(&self) -> Result<(), Error> {
        let bad = |field: &'static str, value: u32| {
            corrupt(
                Location::Unspecified,
                CorruptKind::InvalidValue {
                    field,
                    value: u64::from(value),
                },
            )
        };
        if self.version >> 16 != 2 {
            return Err(Error::unsupported(format!(
                "littlefs version {}.{}",
                self.version >> 16,
                self.version & 0xffff
            )));
        }
        if self.version & 0xffff > 1 {
            return Err(Error::unsupported(format!(
                "littlefs version 2.{} (this reads 2.0 and 2.1)",
                self.version & 0xffff
            )));
        }
        if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&self.block_size)
            || !self.block_size.is_multiple_of(4)
        {
            return Err(bad("block size", self.block_size));
        }
        if self.block_count < 2 {
            return Err(bad("block count", self.block_count));
        }
        if self.name_max == 0 || self.name_max > MAX_NAME_LEN {
            return Err(bad("name max", self.name_max));
        }
        if self.file_max == 0 || self.file_max > MAX_FILE_SIZE {
            return Err(bad("file max", self.file_max));
        }
        if self.attr_max > MAX_ATTR_LEN {
            return Err(bad("attribute max", self.attr_max));
        }
        Ok(())
    }

    /// The bytes of the whole volume.
    pub fn total_bytes(&self) -> u64 {
        u64::from(self.block_size).saturating_mul(u64::from(self.block_count))
    }
}

pub(crate) fn corrupt(location: Location, kind: CorruptKind) -> Error {
    Corruption::new(STRUCTURE, location, kind).into()
}

pub(crate) fn invalid(block: u32, field: &'static str, value: u64) -> Error {
    corrupt(
        Location::Block(u64::from(block)),
        CorruptKind::InvalidValue { field, value },
    )
}

pub(crate) fn le32(buf: &[u8], at: usize) -> Option<u32> {
    let bytes = buf.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([
        *bytes.first()?,
        *bytes.get(1)?,
        *bytes.get(2)?,
        *bytes.get(3)?,
    ]))
}

pub(crate) fn be32(buf: &[u8], at: usize) -> Option<u32> {
    le32(buf, at).map(u32::swap_bytes)
}

/// The data bytes of the CTZ skip-list that hold `n` blocks of file: `n*(B-8) + 8 + 4*popcount(n-1)`
/// (block 0 holds `B` bytes, block `i` holds `B - 4*(ctz(i)+1)`).
pub(crate) fn ctz_capacity(blocks: u64, block_size: u32) -> u64 {
    if blocks == 0 {
        return 0;
    }
    let b = u64::from(block_size);
    blocks
        .saturating_mul(b.saturating_sub(8))
        .saturating_add(8)
        .saturating_add(u64::from(blocks.saturating_sub(1).count_ones()).saturating_mul(4))
}

/// How many blocks a CTZ list of `size` bytes has.
pub(crate) fn ctz_blocks(size: u64, block_size: u32) -> u64 {
    if size == 0 {
        return 0;
    }
    let per = u64::from(block_size).saturating_sub(8).max(1);
    let (mut lo, mut hi) = (1u64, size.checked_div(per).unwrap_or(0).saturating_add(2));
    while lo < hi {
        let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
        if ctz_capacity(mid, block_size) >= size {
            hi = mid;
        } else {
            lo = mid.saturating_add(1);
        }
    }
    lo
}

/// The pointers at the start of block `index` of a CTZ list: none for block 0.
pub(crate) fn ctz_pointers(index: u64) -> u32 {
    if index == 0 {
        0
    } else {
        index.trailing_zeros().saturating_add(1)
    }
}
