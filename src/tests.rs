// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

use std::collections::BTreeMap;
use std::sync::Arc;

use atlas_fs_core::fs::{DirBatch, DirProgress, FileSystem, NodeId, NodeKind, Stream};
use atlas_fs_core::io::block::MemSource;
use sha2::{Digest, Sha256};

use crate::format::{crc32_update, ctz_blocks, ctz_capacity};
use crate::testkit::{SAMPLE, fuzz_open};
use crate::{LittleFs, mount};

const EXPECT: &str = include_str!("../tests/data/small.json");

fn sample() -> LittleFs {
    mount(Arc::new(MemSource::new(SAMPLE.to_vec()))).unwrap()
}

/// path -> sha256 of every file, read through the mount.
fn walk(fs: &LittleFs) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(fs.root(), String::new())];
    while let Some((dir, path)) = stack.pop() {
        let mut stream = fs.read_dir(dir).unwrap();
        let mut batch = DirBatch::default();
        let mut rows = Vec::new();
        loop {
            batch.clear();
            let p = stream.next_batch(&mut batch, 64).unwrap();
            for e in batch.iter() {
                rows.push((e.node, e.name.to_string(), e.kind, e.size));
            }
            if matches!(p, DirProgress::Done) {
                break;
            }
        }
        for (node, name, kind, size) in rows {
            let p = format!("{path}/{name}");
            if kind == NodeKind::Directory {
                stack.push((node, p));
            } else {
                let src = fs.open(node, Stream::Data).unwrap();
                let mut data = vec![0u8; src.len() as usize];
                src.read_at(0, &mut data).unwrap();
                assert_eq!(Some(data.len() as u64), size, "{p}");
                out.insert(
                    p,
                    Sha256::digest(&data)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect::<String>(),
                );
            }
        }
    }
    out
}

fn expected() -> BTreeMap<String, String> {
    EXPECT
        .lines()
        .filter_map(|l| {
            let l = l.trim().trim_end_matches(',').trim_end_matches('"');
            let (k, v) = l.split_once("\": \"")?;
            let k = k.trim_start_matches('"');
            (k.starts_with('/') && v.len() == 64).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

#[test]
fn the_sample_reads_as_the_reference_implementation_made_it() {
    let fs = sample();
    let want = expected();
    assert_eq!(want.len(), 27);
    assert_eq!(walk(&fs), want);
    let geo = fs.geometry();
    assert_eq!(
        (geo.block_size, geo.block_count, geo.version),
        (128, 256, 0x0002_0001)
    );
}

#[test]
fn attributes_and_lookup() {
    let fs = sample();
    let hello = fs.lookup(fs.root(), "hello.txt").unwrap().unwrap();
    assert_eq!(
        fs.read_xattr(hello, "littlefs.0x74", 64).unwrap(),
        Some(b"b0".to_vec())
    );
    let docs = fs.lookup(fs.root(), "docs").unwrap().unwrap();
    let big = fs.lookup(docs, "big.bin").unwrap().unwrap();
    assert_eq!(fs.xattrs(big).unwrap().len(), 1);
    assert!(fs.lookup(docs, "nope").unwrap().is_none());
    assert!(fs.lookup(hello, "x").is_err());
    let empty = fs.lookup(fs.root(), "empty").unwrap().unwrap();
    assert_eq!(fs.metadata(empty).unwrap().kind, NodeKind::Directory);
}

#[test]
fn ranges_inside_a_ctz_file_read_the_same_as_the_whole() {
    let fs = sample();
    let docs = fs.lookup(fs.root(), "docs").unwrap().unwrap();
    let big = fs.lookup(docs, "big.bin").unwrap().unwrap();
    let src = fs.open(big, Stream::Data).unwrap();
    let mut whole = vec![0u8; 5000];
    src.read_at(0, &mut whole).unwrap();
    for (start, len) in [
        (0usize, 1usize),
        (119, 3),
        (120, 130),
        (4999, 1),
        (2500, 2500),
        (1, 4998),
    ] {
        let mut part = vec![0u8; len];
        src.read_at(start as u64, &mut part).unwrap();
        assert_eq!(part, whole[start..start + len]);
    }
    assert!(src.read_at(4999, &mut [0u8; 2]).is_err());
}

#[test]
fn ctz_arithmetic() {
    // Block 0 holds the whole block, block 1 loses one pointer, block 2 two, block 4 three.
    assert_eq!(ctz_capacity(1, 128), 128);
    assert_eq!(ctz_capacity(2, 128), 128 + 124);
    assert_eq!(ctz_capacity(3, 128), 128 + 124 + 120);
    assert_eq!(ctz_capacity(4, 128), 128 + 124 + 120 + 124);
    assert_eq!(ctz_capacity(5, 128), 128 + 124 + 120 + 124 + 116);
    for size in [1u64, 127, 128, 129, 5000, 1 << 20, u64::from(u32::MAX >> 1)] {
        let n = ctz_blocks(size, 128);
        assert!(ctz_capacity(n, 128) >= size);
        assert!(ctz_capacity(n - 1, 128) < size);
    }
}

#[test]
fn the_crc_is_the_reflected_one_without_a_final_xor() {
    // The check value of CRC-32 ("123456789" = 0xcbf43926) before its final XOR.
    assert_eq!(
        crc32_update(0xffff_ffff, b"123456789"),
        0xcbf4_3926 ^ 0xffff_ffff
    );
}

#[test]
fn a_damaged_block_falls_back_to_its_partner_or_fails_cleanly() {
    let mut data = SAMPLE.to_vec();
    // Flip a byte in the middle of every block, one block at a time: never a panic, and a damaged
    // image either mounts or says why.
    for block in 0..256usize {
        let mut d = data.clone();
        d[block * 128 + 60] ^= 0x55;
        fuzz_open(&d);
    }
    // Truncated, and zeros.
    data.truncate(1000);
    fuzz_open(&data);
    fuzz_open(&vec![0u8; 8192]);
    fuzz_open(&vec![0xffu8; 8192]);
}

#[test]
fn hostile_pointers_are_refused() {
    // Point the root's hard tail and a folder entry at blocks far past the end: errors, not panics.
    let mut d = SAMPLE.to_vec();
    for i in (3..d.len()).step_by(12) {
        d[i] = 0x7f;
    }
    fuzz_open(&d);
    let fs = mount(Arc::new(MemSource::new(SAMPLE[..16384].to_vec())));
    assert!(fs.is_err(), "an image shorter than its superblock says");
}

#[test]
fn a_volume_that_is_not_littlefs_is_refused() {
    assert!(mount(Arc::new(MemSource::new(vec![0u8; 65536]))).is_err());
    let r = mount(Arc::new(MemSource::new(b"MSDOS5.0".repeat(8192))));
    assert!(r.is_err());
    let _ = NodeId(0);
}

/// The B0 images (`X:\disk-atlas-testing\y4-b\images\littlefs`, made by `measure/lfs.py`): every block
/// size, both versions, inline files switched off.
#[test]
#[ignore = "needs the B0 images: set DISK_ATLAS_LITTLEFS_IMAGES to their folder"]
fn the_b0_images_read_as_the_reference_made_them() {
    let dir = std::env::var("DISK_ATLAS_LITTLEFS_IMAGES")
        .unwrap_or_else(|_| "X:/disk-atlas-testing/y4-b/images/littlefs".into());
    let mut seen = 0;
    for name in [
        "v21-4k",
        "v20-4k",
        "vdefault-512",
        "v21-128",
        "v21-64k",
        "v21-noinline",
    ] {
        let Ok(bytes) = std::fs::read(format!("{dir}/{name}.img")) else {
            continue;
        };
        let fs = mount(Arc::new(MemSource::new(bytes))).unwrap();
        let files = walk(&fs);
        let big: Vec<u8> = (0..=255u8).cycle().take(256 * 80).collect();
        let hash = |d: &[u8]| {
            Sha256::digest(d)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        assert_eq!(files["/small.txt"], hash(b"hello\n"), "{name}");
        assert_eq!(files["/dir/big.bin"], hash(&big), "{name}");
        assert_eq!(files["/dir/sub/empty"], hash(b""), "{name}");
        let kept: Vec<usize> = (0..60).filter(|i| i % 3 != 0).collect();
        for i in &kept {
            assert_eq!(
                files[&format!("/dir/sub/f{i:02}")],
                hash(&vec![b'x'; *i]),
                "{name} f{i}"
            );
        }
        assert_eq!(files.len(), 3 + kept.len(), "{name}");
        let small = fs.lookup(fs.root(), "small.txt").unwrap().unwrap();
        assert_eq!(
            fs.read_xattr(small, "littlefs.0x74", 8).unwrap(),
            Some(b"b0".to_vec())
        );
        seen += 1;
    }
    assert!(seen > 0, "no image found in {dir}");
}
