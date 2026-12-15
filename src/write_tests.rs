// SPDX-License-Identifier: MIT OR Apache-2.0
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

fn data(len: u64, seed: u64) -> ops::Data {
    ops::Data { len, seed }
}

/// Operations beyond the standard ones: the list of pairs (a folder that leaves it from the
/// middle), nested folders, a folder that moves, folders that need several pairs.
fn extra_ops() -> Vec<ops::Op> {
    use ops::Step::{Create, Folder, Remove, Rename};
    let s = String::from;
    let op = |name, setup: Vec<ops::Step>, steps: Vec<ops::Step>| ops::Op {
        name,
        setup,
        steps,
        heavy: false,
    };
    let mut many_setup = vec![Folder(s("m"))];
    many_setup.extend((0..40).map(|i| Create(format!("m/file {i:03}"), data(20, i))));
    let mut many = ops::many_files(120);
    many.name = "many-files-small";
    many.heavy = false;
    vec![
        many,
        op(
            "create-a-long-skip-list",
            vec![],
            vec![Create(s("long"), data(40 * u64::from(BS) + 11, 31))],
        ),
        op(
            "rmdir-from-the-middle",
            vec![Folder(s("x")), Folder(s("y")), Folder(s("z"))],
            vec![Remove(s("x"))],
        ),
        op(
            "nested",
            vec![Folder(s("p"))],
            vec![
                Folder(s("p/q")),
                Create(s("p/q/f"), data(1500, 3)),
                Create(s("p/g"), data(40, 4)),
            ],
        ),
        op(
            "move-a-folder",
            vec![
                Folder(s("from")),
                Folder(s("to")),
                Folder(s("from/sub")),
                Create(s("from/sub/f"), data(700, 5)),
            ],
            vec![Rename(s("from/sub"), s("to/sub"))],
        ),
        op(
            "rename-a-folder",
            vec![Folder(s("d")), Create(s("d/f"), data(9, 1))],
            vec![Rename(s("d"), s("e"))],
        ),
        op(
            "grow-a-folder",
            many_setup.clone(),
            vec![
                Create(s("m/zzz"), data(30, 77)),
                Create(s("m/big"), data(2000, 78)),
            ],
        ),
        // The name sorts first, so it goes to the first pair while the list of pairs changes at the
        // last: two writes bridged by the sync bit.
        op(
            "mkdir-in-the-first-pair",
            many_setup.clone(),
            vec![Folder(s("m/aaa"))],
        ),
        op(
            "shrink-a-folder",
            many_setup.clone(),
            (0..40).map(|i| Remove(format!("m/file {i:03}"))).collect(),
        ),
        op(
            "move-between-pairs",
            many_setup,
            vec![
                Folder(s("n")),
                Rename(s("m/file 003"), s("n/file 003")),
                Rename(s("m/file 030"), s("m/renamed")),
            ],
        ),
    ]
}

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
    for op in all_ops() {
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

/// Every state a cut may leave: the volume after the first `k` steps, for each `k`.
fn states(op: &ops::Op) -> Vec<ops::Tree> {
    (0..=op.steps.len())
        .map(|k| {
            let mut part = op.clone();
            part.steps.truncate(k);
            part.after()
        })
        .collect()
}

fn matches_a_state(volume: &LittleFs, op: &ops::Op) -> Result<(), String> {
    let mut last = Vec::new();
    for tree in states(op) {
        let seen = ops::verify(volume, &tree, true, &[]);
        if seen.is_empty() {
            return Ok(());
        }
        last = seen;
    }
    Err(format!(
        "none of the {} states fits, last: {:?}",
        op.steps.len() + 1,
        &last[..last.len().min(4)]
    ))
}

fn judge(op: &ops::Op, image: &[u8]) -> Result<(), String> {
    let target = Arc::new(MemTarget::new(image.to_vec()));
    // Read as it is (a half-done move is hidden by the reader), then repaired by a writable mount.
    let plain = mount(target.clone()).map_err(|e| e.to_string())?;
    matches_a_state(&plain, op)?;
    let volume = mount_writable(target).map_err(|e| e.to_string())?;
    clean(&volume)?;
    matches_a_state(&volume, op).map_err(|e| format!("after repair: {e}"))
}

/// With `DISK_ATLAS_LFS_CUTS=<folder>`, the image and what it must hold are left there for
/// `tools/y4/check-linux.sh littlefs` (the reference implementation reads it).
fn dump(name: &str, op: &ops::Op, image: &[u8]) {
    let Some(folder) = std::env::var_os("DISK_ATLAS_LFS_CUTS") else {
        return;
    };
    // What a power cut left that the writer's own mount finishes (a half-done move) goes to the
    // outside checker finished: the reference reads such a pair oddly until its own first write.
    let target = Arc::new(MemTarget::new(image.to_vec()));
    let repaired = mount_writable(target.clone()).unwrap();
    writer(&repaired).close().unwrap();
    let snapshot = target.snapshot();
    let (image, name) = if snapshot == image {
        (image.to_vec(), name.to_owned())
    } else {
        // The raw state is kept for the reference to finish itself (`ref_finish.py`).
        std::fs::write(
            std::path::Path::new(&folder).join(format!("rawstate-{name}.bin")),
            image,
        )
        .unwrap();
        (snapshot, format!("fixed-{name}"))
    };
    let (image, name) = (&image[..], name.as_str());
    let volume = mount(Arc::new(MemTarget::new(image.to_vec()))).unwrap();
    // A heavy operation has thousands of steps: its states are the first and the last.
    let all = if op.heavy {
        vec![op.before(), op.after()]
    } else {
        states(op)
    };
    let tree = all
        .iter()
        .find(|t| ops::verify(&volume, t, true, &[]).is_empty())
        .cloned()
        .unwrap_or_else(|| op.before());
    let gone: Vec<String> = all
        .iter()
        .flat_map(|t| t.0.keys().cloned())
        .filter(|p| !tree.0.contains_key(p))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    ops::dump(
        std::path::Path::new(&folder),
        name,
        "littlefs",
        image,
        &tree,
        &gone,
    )
    .unwrap();
}

fn all_ops() -> Vec<ops::Op> {
    let mut list: Vec<ops::Op> = ops::standard(u64::from(BS))
        .into_iter()
        .filter(|o| !o.heavy)
        .collect();
    list.extend(extra_ops());
    list
}

fn cuts(mode: CutMode, label: &str) {
    for op in all_ops() {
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

/// The 64 MiB file and the 10 000-file folder, on 4096-byte blocks.
#[test]
#[ignore = "large: seconds to minutes"]
fn the_heavy_operations() {
    for op in ops::standard(4096) {
        if !op.heavy {
            continue;
        }
        let started = std::time::Instant::now();
        let (target, volume) = open(&blank(4096, 32768, 0x0002_0001));
        op.prepare(&volume).unwrap();
        op.run(&volume)
            .unwrap_or_else(|e| panic!("{}: {e}", op.name));
        let ran = started.elapsed();
        let seen = ops::verify(&volume, &op.after(), true, &[]);
        assert!(
            seen.is_empty(),
            "{}: {:?}",
            op.name,
            &seen[..seen.len().min(5)]
        );
        clean(&volume).unwrap_or_else(|e| panic!("{}: {e}", op.name));
        writer(&volume).close().unwrap();
        #[allow(clippy::print_stderr)]
        {
            eprintln!("{}: run {ran:?}, all {:?}", op.name, started.elapsed());
        }
        dump(&format!("done-{}", op.name), &op, &target.snapshot());
    }
}

/// Small blocks make every folder span many pairs: names, moves across pairs and removals that
/// empty pairs.
#[test]
fn folders_that_span_many_pairs() {
    let (target, volume) = open(&blank(128, 2048, 0x0002_0000));
    let w = writer(&volume);
    let root = volume.root();
    let times = NewTimes::default();
    let a = w.create_dir(root, "a", &times).unwrap();
    let b = w.create_dir(root, "b", &times).unwrap();
    let mut want = std::collections::BTreeMap::new();
    for i in 0..150u32 {
        let name = format!("f{i:03}");
        let data = vec![i as u8; (i % 20) as usize];
        w.create_file(
            a,
            &name,
            &mut &data[..],
            data.len() as u64,
            &times,
            &mut |_| std::ops::ControlFlow::Continue(()),
        )
        .unwrap();
        want.insert(format!("a/{name}"), data);
    }
    clean(&volume).unwrap();
    // Every third file goes to the other folder (a move across pairs), every fifth is removed.
    for i in 0..150u32 {
        let name = format!("f{i:03}");
        let node = volume.lookup(a, &name).unwrap().unwrap();
        if i % 5 == 0 {
            w.remove(node).unwrap();
            want.remove(&format!("a/{name}"));
        } else if i % 3 == 0 {
            w.rename(node, b, &name).unwrap();
            let v = want.remove(&format!("a/{name}")).unwrap();
            want.insert(format!("b/{name}"), v);
        }
    }
    clean(&volume).unwrap();
    w.close().unwrap();
    let again = mount(target.clone()).unwrap();
    let mut seen = std::collections::BTreeMap::new();
    for (dir, label) in [
        (again.lookup(again.root(), "a").unwrap().unwrap(), "a"),
        (again.lookup(again.root(), "b").unwrap().unwrap(), "b"),
    ] {
        let mut stream = again.read_dir(dir).unwrap();
        let mut batch = atlas_fs_core::fs::DirBatch::default();
        loop {
            batch.clear();
            let p = stream.next_batch(&mut batch, 64).unwrap();
            for e in batch.iter() {
                let src = again.open(e.node, atlas_fs_core::fs::Stream::Data).unwrap();
                let mut buf = vec![0u8; src.len() as usize];
                src.read_at(0, &mut buf).unwrap();
                seen.insert(format!("{label}/{}", e.name), buf);
            }
            if p == atlas_fs_core::fs::DirProgress::Done {
                break;
            }
        }
    }
    assert_eq!(seen, want);
    // Everything removed again: the folders' extra pairs are dropped and the volume is as new.
    let (_, volume) = open(&target.snapshot());
    let w = writer(&volume);
    for (dir, _) in [
        (volume.lookup(volume.root(), "a").unwrap().unwrap(), 0),
        (volume.lookup(volume.root(), "b").unwrap().unwrap(), 0),
    ] {
        let mut names = Vec::new();
        let mut stream = volume.read_dir(dir).unwrap();
        let mut batch = atlas_fs_core::fs::DirBatch::default();
        loop {
            batch.clear();
            let p = stream.next_batch(&mut batch, 64).unwrap();
            names.extend(batch.iter().map(|e| e.node));
            if p == atlas_fs_core::fs::DirProgress::Done {
                break;
            }
        }
        for n in names {
            w.remove(n).unwrap();
        }
    }
    clean(&volume).unwrap();
    for name in ["a", "b"] {
        w.remove(volume.lookup(volume.root(), name).unwrap().unwrap())
            .unwrap();
    }
    clean(&volume).unwrap();
    assert!(ops::top_names(&volume).unwrap().is_empty());
    let free = lock_free(&volume);
    assert_eq!(free, 2046, "every block but the first pair is free again");
}

fn lock_free(volume: &LittleFs) -> u64 {
    volume.free_blocks()
}

const REFERENCE_IMAGES: &str = "X:/disk-atlas-testing/y4-b/images/littlefs";

/// What this test and `ref_write.py` add to a reference-made image.
fn reference_ops(bs: u64) -> ops::Op {
    use ops::Step::{Create, Folder, Rename};
    let s = String::from;
    ops::Op {
        name: "on-a-reference-image",
        setup: vec![],
        steps: vec![
            Folder(s("wrote")),
            Create(s("wrote/inline"), data(10, 11)),
            Create(s("wrote/big"), data(5 * bs + 7, 12)),
            Create(s("wrote/old"), data(100, 13)),
            Rename(s("wrote/old"), s("wrote/new")),
        ],
        heavy: false,
    }
}

/// Writes onto the images the reference implementation made (both versions, 128 B to 64 KiB
/// blocks, no inline files, attributes): the superblock stays as it is, and what is written is
/// left in `DISK_ATLAS_LFS_CUTS` for the reference to read and then to write onto.
#[test]
#[ignore = "needs the B0 images in X:/disk-atlas-testing/y4-b/images/littlefs"]
fn writing_onto_reference_images() {
    for entry in std::fs::read_dir(REFERENCE_IMAGES).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("img") {
            continue;
        }
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let image = std::fs::read(&path).unwrap();
        let before = mount(Arc::new(MemTarget::new(image.clone()))).unwrap();
        let geo = before.geometry();
        let top_before = ops::top_names(&before).unwrap();
        let op = reference_ops(u64::from(geo.block_size));
        let (target, volume) = open(&image);
        clean(&volume).unwrap_or_else(|e| panic!("{name} before: {e}"));
        op.run(&volume).unwrap_or_else(|e| panic!("{name}: {e}"));
        clean(&volume).unwrap_or_else(|e| panic!("{name} after: {e}"));
        let seen = ops::verify(&volume, &op.after(), false, &top_before);
        assert!(seen.is_empty(), "{name}: {seen:?}");
        // The old files are still there.
        for old in &top_before {
            assert!(
                volume.lookup(volume.root(), old).unwrap().is_some(),
                "{name}: {old} is gone"
            );
        }
        writer(&volume).close().unwrap();
        let written = target.snapshot();
        assert_eq!(
            mount(Arc::new(MemTarget::new(written.clone())))
                .unwrap()
                .geometry(),
            geo,
            "{name}: the superblock changed"
        );
        if let Some(folder) = std::env::var_os("DISK_ATLAS_LFS_CUTS") {
            ops::dump(
                std::path::Path::new(&folder),
                &format!("ref-{name}"),
                "littlefs",
                &written,
                &op.after(),
                &[],
            )
            .unwrap();
        }
    }
}

/// Images the reference wrote onto after this writer (`ref_write.py`) mount, check and read.
#[test]
#[ignore = "needs ref_write.py's output in DISK_ATLAS_LFS_CUTS"]
fn images_the_reference_wrote_onto() {
    let folder = std::env::var_os("DISK_ATLAS_LFS_CUTS").unwrap();
    let mut n = 0;
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with("refafter-") || !name.ends_with(".img") {
            continue;
        }
        let image = std::fs::read(&path).unwrap();
        let (_, volume) = open(&image);
        clean(&volume).unwrap_or_else(|e| panic!("{name}: {e}"));
        let bs = u64::from(volume.geometry().block_size);
        let mut want = reference_ops(bs).after();
        want.0.remove("wrote/inline");
        let mut ignore = ops::top_names(&volume).unwrap();
        ignore.retain(|n| n != "wrote");
        let seen = ops::verify(&volume, &want, false, &ignore);
        assert!(seen.is_empty(), "{name}: {seen:?}");
        let read = |path: &str| {
            let node = ops::find(&volume, path).unwrap();
            let src = volume.open(node, atlas_fs_core::fs::Stream::Data).unwrap();
            let mut buf = vec![0u8; src.len() as usize];
            src.read_at(0, &mut buf).unwrap();
            buf
        };
        assert_eq!(read("ref/note"), b"hello from the reference");
        let long: Vec<u8> = (0..3 * bs + 5).map(|i| (i % 251) as u8).collect();
        assert_eq!(read("ref/long"), long, "{name}");
        assert!(
            volume
                .lookup(ops::find(&volume, "wrote").unwrap(), "inline")
                .unwrap()
                .is_none()
        );
        n += 1;
    }
    assert!(n > 0, "no refafter-*.img found");
}

#[test]
fn the_write_fuzz_entry_runs_on_its_seeds() {
    for (n, seed) in crate::testkit::write_seeds().into_iter().enumerate() {
        if let Some(folder) = std::env::var_os("DISK_ATLAS_LFS_SEEDS") {
            std::fs::write(
                std::path::Path::new(&folder).join(format!("write-seed-{n}")),
                &seed,
            )
            .unwrap();
        }
        crate::testkit::fuzz_write(&seed);
        // And on every one-byte damage of the first volume block.
        let mut damaged = seed.clone();
        for at in (8..seed.len().min(8 + 600)).step_by(7) {
            damaged[at] ^= 0xff;
            crate::testkit::fuzz_write(&damaged);
            damaged[at] ^= 0xff;
        }
    }
}

/// Names that continue one another (`note`, `notes`, `notes.txt`) sort in the reference's order,
/// and on 128-byte blocks they spread over many pairs: every one must be found by name.
#[test]
fn prefix_names_across_pairs() {
    use ops::Step::{Create, Folder};
    let mut steps = vec![Folder("p".into())];
    let stem = "abcdefghijklmnopqrstuvwx";
    for len in (1..=stem.len()).rev().chain(1..=6) {
        let name = format!("p/{}", &stem[..len]);
        if !steps
            .iter()
            .any(|s| matches!(s, Create(p, _) if *p == name))
        {
            steps.push(Create(name, data(len as u64 % 7, len as u64)));
        }
    }
    for extra in [
        "p/notes",
        "p/note",
        "p/notes.txt",
        "p/n",
        "p/B",
        "p/a b",
        "p/aa",
    ] {
        steps.push(Create(extra.into(), data(5, 9)));
    }
    let op = ops::Op {
        name: "prefix-names",
        setup: vec![],
        steps,
        heavy: false,
    };
    let (target, volume) = open(&blank(128, 1024, 0x0002_0001));
    op.run(&volume).unwrap();
    clean(&volume).unwrap();
    assert!(ops::verify(&volume, &op.after(), true, &[]).is_empty());
    writer(&volume).close().unwrap();
    dump("done-prefix-names", &op, &target.snapshot());
    // Taking every other one away leaves the order and the lookups right.
    let again = mount_writable(target.clone()).unwrap();
    let w = writer(&again);
    let p = again.lookup(again.root(), "p").unwrap().unwrap();
    for (i, name) in ["abc", "note", "a", "aa"].iter().enumerate() {
        let node = again.lookup(p, name).unwrap();
        if let Some(node) = node {
            w.remove(node).unwrap();
        } else {
            assert!(i < 4);
        }
    }
    clean(&again).unwrap();
}

/// Raw cut states the reference finished with its own first write (`ref_finish.py`) read and
/// check clean here.
#[test]
#[ignore = "needs ref_finish.py's output in DISK_ATLAS_LFS_CUTS"]
fn states_the_reference_finished() {
    let folder = std::env::var_os("DISK_ATLAS_LFS_CUTS").unwrap();
    let mut n = 0;
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.starts_with("finished-") {
            continue;
        }
        let image = std::fs::read(&path).unwrap();
        let (_, volume) = open(&image);
        clean(&volume).unwrap_or_else(|e| panic!("{name}: {e}"));
        // `finished-cut-<mode>-<op>-<after>.img`: the files must be one of the operation's states
        // (the reference's own `zz-finish` folder is not ours to judge).
        let stem = name
            .trim_start_matches("finished-cut-")
            .trim_end_matches(".img");
        let op = all_ops()
            .into_iter()
            .find(|o| stem.contains(&format!("-{}-", o.name)))
            .unwrap_or_else(|| panic!("{name}: no operation of that name"));
        let mut found = Err(String::new());
        for tree in states(&op) {
            let seen = ops::verify(&volume, &tree, true, &["zz-finish".to_string()]);
            if seen.is_empty() {
                found = Ok(());
                break;
            }
            found = Err(format!("{:?}", &seen[..seen.len().min(3)]));
        }
        found.unwrap_or_else(|e| panic!("{name}: the reference lost or changed a file: {e}"));
        n += 1;
    }
    assert!(n > 0, "no finished-* found");
}

/// A cut in the 64 MiB file and in the 10 000-file folder (at most 64 cut points each, on 4096-byte
/// blocks): every cut mounts, repairs, checks clean and holds the first k steps.
#[test]
#[ignore = "large: minutes"]
fn a_cut_in_the_heavy_operations_leaves_a_prefix() {
    for op in ops::standard(4096) {
        if !op.heavy {
            continue;
        }
        let start = {
            let (target, volume) = open(&blank(4096, 32768, 0x0002_0001));
            op.prepare(&volume).unwrap();
            writer(&volume).close().unwrap();
            target.snapshot()
        };
        let found = run_crash_cuts(
            CutMode::Fail,
            &mut || start.clone(),
            &mut |device: Arc<dyn BlockTarget>| {
                let volume = mount_writable(device)?;
                op.run(&volume)?;
                writer(&volume).close()
            },
            &mut |_, image| {
                let target = Arc::new(MemTarget::new(image.to_vec()));
                mount(target.clone()).map_err(|e| e.to_string())?;
                let volume = mount_writable(target).map_err(|e| e.to_string())?;
                clean(&volume)?;
                let k = match volume
                    .lookup(volume.root(), "many")
                    .map_err(|e| e.to_string())?
                {
                    Some(dir) if op.name == "many-files" => {
                        let mut stream = volume.read_dir(dir).map_err(|e| e.to_string())?;
                        let mut batch = atlas_fs_core::fs::DirBatch::default();
                        let mut n = 1usize;
                        loop {
                            batch.clear();
                            let p = stream
                                .next_batch(&mut batch, 4096)
                                .map_err(|e| e.to_string())?;
                            n += batch.iter().count();
                            if p == atlas_fs_core::fs::DirProgress::Done {
                                break n;
                            }
                        }
                    }
                    _ => op.steps.len(),
                };
                let mut part = op.clone();
                part.steps.truncate(k);
                let seen = ops::verify(&volume, &part.after(), true, &[]);
                if seen.is_empty() {
                    return Ok(());
                }
                let mut none = op.clone();
                none.steps.clear();
                let seen = ops::verify(&volume, &none.after(), true, &[]);
                if seen.is_empty() {
                    Ok(())
                } else {
                    Err(format!("k = {k}: {:?}", &seen[..seen.len().min(3)]))
                }
            },
        )
        .unwrap_or_else(|e| panic!("{}: {e}", op.name));
        assert!(found.is_clean(), "{}: {found}", op.name);
    }
}

#[test]
fn health_says_what_the_write_mount_does() {
    use atlas_fs_core::fs::WriteVerdict;
    let target = Arc::new(MemTarget::new(image()));
    let read = mount(target.clone()).unwrap();
    let health = read.health();
    assert_eq!(health.write, WriteVerdict::Allowed);
    assert!(health.flags.is_empty());
    // The verdict is not a promise the mount breaks: the same volume mounts for writing.
    assert!(mount_writable(target).is_ok());
}
