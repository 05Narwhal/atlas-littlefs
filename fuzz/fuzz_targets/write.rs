// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Mounts arbitrary bytes as a writable littlefs image and writes a few things.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    atlas_littlefs::testkit::fuzz_write(data);
});
