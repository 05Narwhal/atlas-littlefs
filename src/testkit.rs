// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Julian A. Loy.

//! The fuzz entry point and the sample image.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::unwrap_used
)]

use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeId, NodeKind, Stream};
use atlas_fs_core::io::block::MemSource;

use crate::mount;

/// A 32 KiB image (128-byte blocks) made by the reference implementation: folders, inline files,
/// a file of 5000 bytes in a CTZ list, user attributes, a folder that needed more than one pair.
pub const SAMPLE: &[u8] = include_bytes!("../tests/data/small.lfs");

/// Mounts `data` and reads everything reachable, bounded. Never panics.
pub fn fuzz_open(data: &[u8]) {
    let Ok(fs) = mount(Arc::new(MemSource::new(data.to_vec()))) else {
        return;
    };
    let mut stack = vec![(fs.root(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        visited += 1;
        if visited > 2000 || depth > 16 {
            continue;
        }
        let Ok(mut stream) = fs.read_dir(dir) else {
            continue;
        };
        let mut batch = DirBatch::default();
        let mut rows = Vec::new();
        for _ in 0..64 {
            batch.clear();
            let Ok(progress) = stream.next_batch(&mut batch, 256) else {
                break;
            };
            for e in batch.iter() {
                rows.push((e.node, e.kind));
            }
            if matches!(progress, DirProgress::Done) {
                break;
            }
        }
        for (node, kind) in rows.into_iter().take(512) {
            let _ = fs.metadata(node);
            let _ = fs.xattrs(node);
            match kind {
                NodeKind::Directory => stack.push((node, depth + 1)),
                _ => {
                    if let Ok(src) = fs.open(node, Stream::Data) {
                        let len = src.len().min(1 << 16);
                        let mut buf = vec![0u8; len as usize];
                        let _ = src.read_at(0, &mut buf);
                    }
                }
            }
        }
    }
    let _ = fs.lookup(NodeId(0), "x");
}

/// A blank volume as the reference makes one: both blocks of the first pair hold the superblock
/// (revisions 0 and 1), every other block is erased. `version` is 0x0002_0000 or 0x0002_0001.
pub fn blank(block_size: u32, block_count: u32, version: u32) -> Vec<u8> {
    use crate::meta::{Block, Entry, Struct};
    let mut body = Vec::new();
    for v in [version, block_size, block_count, 255, 0x7fff_ffff, 1022] {
        body.extend_from_slice(&v.to_le_bytes());
    }
    let sb = Block {
        rev: 0,
        blk: 0,
        entries: vec![Entry {
            name: Some(b"littlefs".to_vec()),
            ftype: 0xff,
            st: Some(Struct::Inline(body)),
            attrs: Vec::new(),
        }],
        tail: None,
        gdelta: [0; 12],
        end: 0,
    };
    let bs = block_size as usize;
    let mut image = vec![0xffu8; bs * block_count as usize];
    for rev in 0..2u32 {
        let bytes = crate::write::serialize(bs, rev, &sb).unwrap();
        image[bs * rev as usize..bs * (rev as usize + 1)].copy_from_slice(&bytes);
    }
    image
}
