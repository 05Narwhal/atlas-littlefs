## Versions and layout

littlefs is the small, power-loss-safe file system of microcontrollers. This crate reads and writes versions **2.0 and 2.1**. Other versions are refused.

A volume is made of equal blocks, 104 bytes to 16 MiB each. Its superblock sits in blocks 0 and 1 and records the settings, which [`Geometry`] holds.

- **Folders** are lists of *metadata pairs*. A pair is two blocks, and the one with the newer revision is current. Each block is a log of commits, each with a checksum.
- **Small files** are stored inside the metadata.
- **Larger files** are *CTZ skip-lists*: each data block points back to earlier ones, so a read can jump to any offset.
- **User attributes** are small values on an entry, numbered 0 to 255.

littlefs stores no dates, owners, permissions or links.

## Opening a volume

[`mount`] reads a volume from a source that holds the flash image, starting at block 0. The block size and count come from the superblock.

```rust,no_run
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::io::file::FileSource;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let source = Arc::new(FileSource::open(Path::new("flash.bin"))?);
let volume = atlas_littlefs::mount(source)?;
let geometry = volume.geometry();
println!("{} blocks of {} bytes", geometry.block_count, geometry.block_size);
# Ok(())
# }
```

If block 0 is damaged, the superblock of block 1 is used, and every power of two is tried as the block size. If you know the size, give it in [`MountOptions::block_size`] to [`mount_with`].

Mounting fails when no superblock is found, when its settings are out of range, and when the source is shorter than the volume.

## Reading files and folders

[`LittleFs`] implements [`FileSystem`](atlas_fs_core::fs::FileSystem).

```rust,no_run
use atlas_fs_core::error::Result;
use atlas_fs_core::fs::{FileSystem, Stream};
use atlas_fs_core::io::block::BlockSource;

fn read_config(volume: &atlas_littlefs::LittleFs) -> Result<Option<Vec<u8>>> {
    let Some(node) = volume.lookup(volume.root(), "config.json")? else {
        return Ok(None);
    };
    let content = volume.open(node, Stream::Data)?;
    let mut bytes = vec![0; content.len() as usize];
    content.read_at(0, &mut bytes)?;
    for attribute in volume.xattrs(node)? {
        println!("{}: {} bytes", attribute.name, attribute.size);
    }
    Ok(Some(bytes))
}
```

- **Names** are case-sensitive. Bytes that are not UTF-8 are replaced.
- **Node ids** are handed out as entries are seen. An id is only good for the mount that gave it.
- **User attributes** are extended attributes named by [`attr_name`], such as `littlefs.0x74`.
- **A move that a power cut left half done** reads as finished: the old name is gone.

Metadata is protected by checksums. File data is not, so damage in a file's blocks is not detected.

## Writing

[`mount_writable`] takes a [`BlockTarget`](atlas_fs_core::io::block::BlockTarget).

**Mounting for writing can itself write.** It first finishes a half-done move and drops metadata pairs that no folder reaches.

```rust,no_run
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

use atlas_fs_core::fs::{FileSystem, FileSystemWrite, NewTimes};
use atlas_fs_core::io::file::FileTarget;

# fn main() -> Result<(), atlas_fs_core::error::Error> {
let target = Arc::new(FileTarget::open(Path::new("flash.bin"))?);
let volume = atlas_littlefs::mount_writable(target)?;

let times = NewTimes::default();
let folder = volume.create_dir(volume.root(), "logs", &times)?;
let text = b"boot ok\n";
volume.create_file(folder, "boot.log", &mut &text[..], text.len() as u64, &times, &mut |_| {
    ControlFlow::Continue(())
})?;
println!("{} blocks free", volume.free_blocks());
volume.close()?;
# Ok(())
# }
```

### Operations

| Operation | Call | Notes |
|---|---|---|
| New folder, new file | `create_dir`, `create_file` | |
| Replace a file's content | `overwrite` | new blocks first, then the entry |
| Rename and move | `rename` | a folder cannot move into itself |
| Remove | `remove` | files and empty folders |
| User attributes | `write_xattr`, `remove_xattr` | names from [`attr_name`], within the volume's attribute limit |

Names are limited by the volume's `name_max`, and cannot be `.` or `..` or contain `/` or a null byte. A file is limited by `file_max`. Links, dates, attributes and permissions are not supported: the format has no place for them.

### When changes reach the disk

Each operation writes as it runs. A change to a folder writes one whole block, to the older block of the pair, with the revision one higher. If the write stops, the old block is still current. A change that needs two pairs is ordered so that the first write does not show on its own, or is finished by the next writable mount.

`close` flushes the target. There is no free map on disk: a block is free when nothing reaches it, so blocks cannot leak.

### What is refused and not done

- Volumes of more than 67,108,864 blocks are not written.
- The writer is for images and block devices. It writes whole blocks and has no erase step.
- It does not spread wear and does not work around bad blocks.
- A content source opened before a file is overwritten or removed still points at the old blocks. Open it again after writing.

## Checking and safety

`check`, on a volume mounted for writing, walks every folder and the list of pairs. It reports damage, and what a power cut leaves, as a [`CheckReport`](atlas_fs_core::fs::CheckReport). It does not repair.

Mounting for writing does not refuse a volume for what `check` finds. On a volume you do not trust, run `check` before you change anything.

```rust,no_run
use atlas_fs_core::error::Result;
use atlas_fs_core::fs::FileSystemWrite;

fn is_damaged(volume: &atlas_littlefs::LittleFs) -> Result<bool> {
    Ok(!volume.check()?.is_crash_safe())
}
```

### Safety

- No `unsafe`. The crate forbids it.
- Every block pointer, tag length, id and count is checked against the superblock. Chains are checked for loops.

### How it is tested

The reference implementation, through `littlefs-python`, mounts the images this crate writes and compares every file, also after a write was cut off. **It has not been tested with images taken from real devices.**

[`CAPABILITIES`] is the same information as data: each feature, read and write, and how it is known.
