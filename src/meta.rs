// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Metadata blocks: the commit log, its CRCs, and the entries it leaves.

use crate::format::{
    ID_NONE, NULL_BLOCK, SIZE_DELETED, T_CREATE, T_CTZSTRUCT, T_DELETE, T_DIRSTRUCT, T_FCRC,
    T_INLINESTRUCT, T_MOVESTATE, T_NAME_SUPERBLOCK, Tag, be32, crc32_update, le32,
};

/// Most ids a pair can hold (`0x3ff` is the "no entry" id).
pub(crate) const MAX_IDS: usize = 0x3ff;

/// What an entry points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Struct {
    /// A folder: its first metadata pair.
    Dir([u32; 2]),
    /// A file small enough to live in the metadata block.
    Inline(Vec<u8>),
    /// A file in a CTZ skip-list.
    Ctz { head: u32, size: u32 },
}

/// One id of a metadata pair after its commits are replayed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Entry {
    pub name: Option<Vec<u8>>,
    /// The name tag's chunk: 1 file, 2 folder, 0xff superblock.
    pub ftype: u8,
    pub st: Option<Struct>,
    /// User attributes: type and value.
    pub attrs: Vec<(u8, Vec<u8>)>,
}

/// The tail pointer of a pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tail {
    /// A hard tail continues the folder; a soft tail only threads the volume's list of pairs.
    pub hard: bool,
    pub pair: [u32; 2],
}

/// One valid metadata block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Block {
    pub rev: u32,
    /// The block number this was read from (set by the fetch of a pair).
    pub blk: u32,
    pub entries: Vec<Entry>,
    pub tail: Option<Tail>,
    /// The XOR of this block's global-state deltas (the move state, 12 bytes).
    pub gdelta: [u8; 12],
    /// Where the last valid commit ends.
    pub end: usize,
}

/// True when `a` is newer than `b` (sequence comparison, as the revision count wraps).
pub(crate) fn newer(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000_0000
}

struct Pending {
    tag: Tag,
    at: usize,
}

/// Reads the commits of one block. `None` when the first commit is not valid (the block is not a
/// metadata block, or was never finished).
pub(crate) fn parse_block(data: &[u8]) -> Option<Block> {
    let rev = le32(data, 0)?;
    let mut block = Block {
        rev,
        blk: 0,
        entries: Vec::new(),
        tail: None,
        gdelta: [0; 12],
        end: 0,
    };
    let mut off = 4usize;
    let mut ptag = 0xffff_ffffu32;
    // Where the checksummed bytes of the current commit start: the block's first byte (the
    // revision count is covered) for the first commit, the end of the previous one after.
    let mut commit_start = 0usize;
    let mut pending: Vec<Pending> = Vec::new();
    let mut first = true;
    while let Some(stored) = be32(data, off) {
        let tag = Tag(stored ^ ptag);
        if !tag.is_valid() {
            break;
        }
        let Some(next) = off
            .checked_add(4)
            .and_then(|v| v.checked_add(tag.data_len()))
        else {
            break;
        };
        if next > data.len() {
            break;
        }
        if tag.type1() == 5 && tag.type3() != T_FCRC {
            // A CRC tag: its first four data bytes are the checksum of everything since the last
            // commit, this tag's own four bytes included.
            if tag.data_len() < 4 {
                break;
            }
            let covered = data.get(commit_start..off.saturating_add(4));
            let Some((covered, stored_crc)) = covered.zip(le32(data, off.saturating_add(4))) else {
                break;
            };
            if crc32_update(0xffff_ffff, covered) != stored_crc {
                break;
            }
            // A commit that checks out but cannot be replayed ends the log, whole.
            let saved = (block.entries.clone(), block.tail, block.gdelta);
            if apply(&mut block, data, &pending).is_none() {
                (block.entries, block.tail, block.gdelta) = saved;
                break;
            }
            pending.clear();
            first = false;
            block.end = next;
            commit_start = next;
            ptag = tag.0 ^ (u32::from(tag.chunk() & 1) << 31);
            off = next;
            continue;
        }
        pending.push(Pending {
            tag,
            at: off.saturating_add(4),
        });
        ptag = tag.0;
        off = next;
    }
    if first { None } else { Some(block) }
}

/// Replays one commit's tags. `None` when a tag cannot be applied.
fn apply(block: &mut Block, data: &[u8], tags: &[Pending]) -> Option<()> {
    for p in tags {
        let tag = p.tag;
        let id = usize::from(tag.id());
        let body = data.get(p.at..p.at.checked_add(tag.data_len())?)?;
        match (tag.type1(), tag.type3()) {
            (4, T_CREATE) => {
                if id > MAX_IDS - 1 || id > block.entries.len() {
                    return None;
                }
                block.entries.insert(id, Entry::default());
            }
            (4, T_DELETE) => {
                if id >= block.entries.len() {
                    return None;
                }
                block.entries.remove(id);
            }
            (0, ty) => {
                let entry = entry_at(block, id)?;
                entry.name = Some(body.to_vec());
                entry.ftype = if ty == T_NAME_SUPERBLOCK {
                    0xff
                } else {
                    tag.chunk()
                };
            }
            (2, ty) => {
                if tag.size() == SIZE_DELETED {
                    continue;
                }
                let entry = entry_at(block, id)?;
                entry.st = Some(match ty {
                    T_DIRSTRUCT => Struct::Dir([le32(body, 0)?, le32(body, 4)?]),
                    T_INLINESTRUCT => Struct::Inline(body.to_vec()),
                    T_CTZSTRUCT => Struct::Ctz {
                        head: le32(body, 0)?,
                        size: le32(body, 4)?,
                    },
                    _ => return None,
                });
            }
            (3, _) => {
                let entry = entry_at(block, id)?;
                let kind = tag.chunk();
                entry.attrs.retain(|(k, _)| *k != kind);
                if tag.size() != SIZE_DELETED {
                    entry.attrs.push((kind, body.to_vec()));
                }
            }
            (6, ty) => {
                if id != usize::from(ID_NONE) || body.len() != 8 {
                    return None;
                }
                let pair = [le32(body, 0)?, le32(body, 4)?];
                block.tail = Some(Tail {
                    hard: ty & 1 == 1,
                    pair,
                });
            }
            (7, T_MOVESTATE) => {
                if body.len() != 12 {
                    return None;
                }
                // A later commit replaces this pair's delta: the delta is not cumulative inside
                // one block.
                block.gdelta.copy_from_slice(body);
            }
            _ => {}
        }
    }
    Some(())
}

fn entry_at(block: &mut Block, id: usize) -> Option<&mut Entry> {
    if id >= MAX_IDS {
        return None;
    }
    if id >= block.entries.len() {
        block
            .entries
            .resize_with(id.checked_add(1)?, Entry::default);
    }
    block.entries.get_mut(id)
}

/// A pair pointer that names two blocks inside the volume (or a null pointer).
pub(crate) fn pair_ok(pair: [u32; 2], block_count: u32) -> bool {
    pair.iter().all(|&b| b < block_count && b != NULL_BLOCK)
}
