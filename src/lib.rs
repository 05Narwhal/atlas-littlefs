// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Read and write littlefs 2.0 and 2.1 images.
//!
//! littlefs is the small power-loss-safe file system of microcontrollers: folders are linked lists
//! of metadata pairs (two blocks, each a log of CRC-protected commits), small files sit inside the
//! metadata, larger ones in CTZ skip-lists. This crate reads a volume through
//! `atlas-fs-core`'s [`FileSystem`](atlas_fs_core::fs::FileSystem) and writes one through
//! [`FileSystemWrite`](atlas_fs_core::fs::FileSystemWrite). The guide below covers each topic.
//!
//! Every length, pointer, id and count read from the image is validated before use; the readers
//! return errors and never panic.
#![doc = include_str!("../docs/guide.md")]
#![forbid(unsafe_code)]
#![warn(
    clippy::arithmetic_side_effects,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::unwrap_used
)]
#![cfg_attr(
    test,
    allow(
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::unwrap_used
    )
)]

mod format;
mod meta;
mod read;
#[cfg(any(test, feature = "test-util"))]
pub mod testkit;
#[cfg(test)]
mod tests;
mod write;
#[cfg(test)]
mod write_tests;

pub use format::{
    Geometry, MAX_ATTR_LEN, MAX_BLOCK_SIZE, MAX_FILE_SIZE, MAX_NAME_LEN, MIN_BLOCK_SIZE,
    crc32_update,
};
pub use read::{LittleFs, MountOptions, attr_name, mount, mount_with};
pub use write::{mount_writable, mount_writable_with};

mod capabilities;
pub use capabilities::CAPABILITIES;
