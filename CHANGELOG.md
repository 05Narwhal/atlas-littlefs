# Changelog

## 26.2.0-a

- `FileSystem::capabilities` and `health`.
- The crate says what it can do, as data; the README table is generated from it.
- Depends on the 26.2.0-a atlas crates.

## 26.1.1-a

- Licence: MIT OR Apache-2.0.

## 26.1.0-a

First release: littlefs of Disk Atlas as its own crate.

- Writes littlefs 2.0 and 2.1 volumes (`mount_writable`): files, folders, overwrite, rename and move, remove, user attributes, pair splits, recovery of a half-done move or list of pairs, `check()`; a `write` fuzz target.
- Reads littlefs 2.0 and 2.1: metadata pairs and their commit logs, folders over several pairs, inline files, CTZ skip-lists, user attributes, half-done moves.
