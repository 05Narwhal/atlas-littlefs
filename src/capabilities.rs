// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.
//! What this crate can do, as data (Y5 A1). The README table is generated from it;
//! `tests/capabilities.rs` fails when the two drift apart.

use atlas_fs_core::capability::{Capabilities, Cell, Feature as F, Kind, Level as L};

const LITTLEFS_READ: &[Cell] = &[
    Cell::new(F::Browse, L::GeneratedImages)
        .proof("release:littlefs")
        .note("littlefs-python mounts and compares 472 images"),
    Cell::new(F::ReadData, L::GeneratedImages).proof("release:littlefs"),
    Cell::new(F::Xattrs, L::Implemented).note("user attributes"),
    Cell::new(F::Journal, L::NotApplicable).note("commit logs are the format itself"),
    Cell::new(F::Acls, L::NotApplicable),
    Cell::new(F::HardLinks, L::NotApplicable),
];

const LITTLEFS_WRITE: &[Cell] = &[
    Cell::new(F::Create, L::GeneratedImages).proof("release:littlefs"),
    Cell::new(F::Rename, L::GeneratedImages).proof("release:littlefs"),
    Cell::new(F::Remove, L::GeneratedImages).proof("release:littlefs"),
    Cell::new(F::Overwrite, L::GeneratedImages).proof("release:littlefs"),
    Cell::new(F::Xattrs, L::GeneratedImages).proof("release:littlefs"),
    Cell::new(F::Check, L::GeneratedImages).proof("release:littlefs"),
    Cell::new(F::CrashSafety, L::GeneratedImages)
        .proof("release:littlefs")
        .note("every pair is written whole to its older block"),
    Cell::new(F::VerifyAfterWrite, L::Implemented).proof("test:a_copy_that_reads_back_wrong_stops_and_names_the_file").note("every file copied in is read back after the commit and compared with the source (done by Disk Atlas, not by this crate); a difference stops the job and names the file"),
];

/// What this crate reads and writes, per feature, and how each is known.
pub const CAPABILITIES: &[Capabilities] = &[Capabilities::new(
    "littlefs",
    "littlefs 2",
    Kind::Filesystem,
    LITTLEFS_READ,
    LITTLEFS_WRITE,
)
.crate_name("atlas-littlefs")
.limits(&["littlefs-python has read the images of test volumes, not those of real devices."])];
