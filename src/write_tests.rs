// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Julian A. Loy.

//! The writer through `FileSystemWrite`: the standard operations, power cuts in each, and what it
//! refuses.

use std::sync::Arc;

use atlas_fs_core::error::Error;
use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NewTimes};
use atlas_fs_core::io::block::{BlockTarget, MemTarget};
use atlas_fs_core::testkit::{CutMode, ops, run_crash_cuts};

use crate::testkit::blank;
use crate::{LittleFs, mount, mount_writable};

const BS: u32 = 512;

fn image() -> Vec<u8> {
    blank(BS, 256, 0x0002_0001)
}

fn open(image: &[u8]) -> (Arc<MemTarget>, LittleFs) {
    let target = Arc::new(MemTarget::new(image.to_vec()));
    let volume = mount_writable(target.clone()).unwrap();
    (target, volume)
}

fn writer(volume: &LittleFs) -> &dyn FileSystemWrite {
    volume.writer().unwrap()
}

fn clean(volume: &LittleFs) -> Result<(), String> {
    let report = writer(volume).check().map_err(|e| e.to_string())?;
    if report.is_clean() {
        Ok(())
    } else {
        Err(format!("check: {:?}", report.problems))
    }
}

fn prepared(op: &ops::Op) -> Vec<u8> {
    let (target, volume) = open(&image());
    op.prepare(&volume).unwrap();
    writer(&volume).close().unwrap();
    target.snapshot()
}

#[test]
fn an_empty_volume_checks_clean_and_reads() {
    let (_, volume) = open(&image());
    clean(&volume).unwrap();
    assert!(ops::top_names(&volume).unwrap().is_empty());
}

#[test]
fn the_standard_operations_read_back_and_check_clean() {
    for op in ops::standard(u64::from(BS)) {
        if op.heavy {
            continue;
        }
        let (target, volume) = open(&prepared(&op));
        op.run(&volume)
            .unwrap_or_else(|e| panic!("{}: {e}", op.name));
        let seen = ops::verify(&volume, &op.after(), true, &[]);
        assert!(seen.is_empty(), "{}: {seen:?}", op.name);
        clean(&volume).unwrap_or_else(|e| panic!("{}: {e}", op.name));
        writer(&volume).close().unwrap();
        dump(&format!("done-{}", op.name), &op, &target.snapshot());
        let again = mount(target.clone()).unwrap();
        let seen = ops::verify(&again, &op.after(), true, &[]);
        assert!(seen.is_empty(), "{} reopened: {seen:?}", op.name);
    }
}

fn judge(op: &ops::Op, image: &[u8]) -> Result<(), String> {
    let target = Arc::new(MemTarget::new(image.to_vec()));
    // Read as it is (a half-done move is hidden by the reader), then repaired by a writable mount.
    let plain = mount(target.clone()).map_err(|e| e.to_string())?;
    let (b, a) = (
        ops::verify(&plain, &op.before(), true, &[]),
        ops::verify(&plain, &op.after(), true, &[]),
    );
    if !(b.is_empty() || a.is_empty()) {
        return Err(format!("neither before ({b:?}) nor after ({a:?})"));
    }
    let volume = mount_writable(target).map_err(|e| e.to_string())?;
    clean(&volume)?;
    let (b, a) = (
        ops::verify(&volume, &op.before(), true, &[]),
        ops::verify(&volume, &op.after(), true, &[]),
    );
    if b.is_empty() || a.is_empty() {
        Ok(())
    } else {
        Err(format!("after repair neither before ({b:?}) nor after ({a:?})"))
    }
}

/// With `DISK_ATLAS_LFS_CUTS=<folder>`, the image and what it must hold are left there for
/// `tools/y4/check-linux.sh littlefs` (the reference implementation reads it).
fn dump(name: &str, op: &ops::Op, image: &[u8]) {
    let Some(folder) = std::env::var_os("DISK_ATLAS_LFS_CUTS") else {
        return;
    };
    let volume = mount(Arc::new(MemTarget::new(image.to_vec()))).unwrap();
    let (tree, gone) = if ops::verify(&volume, &op.after(), true, &[]).is_empty() {
        (op.after(), op.after().gone_since(&op.before()))
    } else {
        (op.before(), Vec::new())
    };
    ops::dump(std::path::Path::new(&folder), name, "littlefs", image, &tree, &gone).unwrap();
}

fn cuts(mode: CutMode, label: &str) {
    for op in ops::standard(u64::from(BS)) {
        if op.heavy {
            continue;
        }
        let start = prepared(&op);
        let found = run_crash_cuts(
            mode,
            &mut || start.clone(),
            &mut |device: Arc<dyn BlockTarget>| {
                let volume = mount_writable(device)?;
                op.run(&volume)?;
                writer(&volume).close()
            },
            &mut |after, image| {
                dump(&format!("cut-{label}-{}-{after}", op.name), &op, image);
                judge(&op, image)
            },
        )
        .unwrap_or_else(|e| panic!("{}: {e}", op.name));
        assert!(found.is_clean(), "{} ({label}): {found}", op.name);
    }
}

#[test]
fn a_cut_in_any_operation_leaves_the_old_volume_or_the_new_one() {
    cuts(CutMode::Fail, "fail");
}

#[test]
fn a_torn_write_leaves_the_old_volume_or_the_new_one() {
    cuts(CutMode::TearSector, "torn");
}

#[test]
fn names_are_refused_when_they_cannot_be_stored() {
    let (_, volume) = open(&image());
    let w = writer(&volume);
    let root = volume.root();
    for bad in ["", ".", "..", "a/b", "a\0b"] {
        assert!(matches!(
            w.create_dir(root, bad, &NewTimes::default()),
            Err(Error::InvalidName { .. })
        ));
    }
    let long = "x".repeat(256);
    assert!(w.check_name(root, &long).is_err());
    w.create_dir(root, "d", &NewTimes::default()).unwrap();
    assert!(matches!(
        w.create_dir(root, "d", &NewTimes::default()),
        Err(Error::AlreadyExists { .. })
    ));
}
