# atlas-littlefs

Read and write [littlefs](https://github.com/littlefs-project/littlefs) 2.0 and 2.1 images in pure Rust, with no driver, no mounting and no `unsafe`. Part of the [Disk Atlas](https://disk-atlas.julianloy.com/docs) family: the image opens as an `atlas-fs-core` `FileSystem`, so a file explorer can list and read it like any other volume.

## Quick start

```rust,no_run
use std::sync::Arc;
use atlas_fs_core::fs::{FileSystem, Stream};
use atlas_fs_core::io::file::FileSource;

let source = Arc::new(FileSource::open("flash.bin".as_ref())?);
let fs = atlas_littlefs::mount(source)?; // block size and count come from the superblock
let node = fs.lookup(fs.root(), "config.json")?.expect("a file called config.json");
let data = fs.open(node, Stream::Data)?;
println!("{} bytes", data.len());
# Ok::<(), atlas_fs_core::error::Error>(())
```

## Features

| Area | Supported |
|---|---|
| Volumes | littlefs 2.0 and 2.1 (v2.1's forward CRCs are skipped), any block size from 104 bytes to 16 MiB, found from the superblock (or given to `mount_with`), the superblock chain that grows as the root pair is compacted |
| Metadata | commit logs with CRC-32 checks, the newer block of a pair, create and delete tags, folders spanning several pairs (hard tails), user attributes (shown as extended attributes `littlefs.0x<type>`), a move a power cut left half done is honoured (the source counts as gone) |
| Files | inline files and CTZ skip-lists, read at any offset through the skip pointers |
| Writing | `mount_writable`: create files and folders, overwrite, rename and move, remove, user attributes. Every change is one whole metadata block written to the pair's older block (so a power cut leaves the old pair or the new one), new data blocks first, folders split over pairs in littlefs's name order, the list of pairs and a half-done move repaired at mount, `check()`. The superblock is never changed; no dates, owners or modes are stored |
| Checks | every block pointer, tag length, id and count is validated against the superblock; chains are cycle-checked and bounded |

The reference implementation (littlefs-python) mounts, walks and compares every file of the images the writer leaves, also after a write cut off at any point. littlefs stores no dates, owners or modes. Names that are not UTF-8 are shown with replacement characters.

Licence: MIT OR Apache-2.0.

## Install

```toml
[dependencies]
atlas-littlefs = "26.2.0-a"
atlas-fs-core = "26.2.0-a"
```

Versions follow `26.MAJOR.MINOR-STAGE`: the year, the major and minor version, and a stage letter (`a` alpha, `b` beta, `s` stable). Cargo treats a stage suffix as a pre-release, so name the version exactly as above.
## Capabilities

<!-- capabilities:littlefs -->
**littlefs 2** (filesystem)

| Feature | Read | Write |
|---|---|---|
| Browse | generated images (`release:littlefs`): littlefs-python mounts and compares 472 images | - |
| Read data | generated images (`release:littlefs`) | - |
| Extended attributes | implemented: user attributes | generated images (`release:littlefs`) |
| Journal | n/a: commit logs are the format itself | n/a |
| ACLs | n/a | n/a |
| Hard links | n/a | n/a |
| Create | - | generated images (`release:littlefs`) |
| Rename and move | - | generated images (`release:littlefs`) |
| Remove | - | generated images (`release:littlefs`) |
| Overwrite | - | generated images (`release:littlefs`) |
| Check | - | generated images (`release:littlefs`) |
| Crash safety | - | generated images (`release:littlefs`): every pair is written whole to its older block |
| Verify after write | - | implemented (`test:a_copy_that_reads_back_wrong_stops_and_names_the_file`): every file copied in is read back after the commit and compared with the source (done by Disk Atlas, not by this crate); a difference stops the job and names the file |

Limits and unsupported features:

- littlefs-python has read the images of test volumes, not those of real devices.
<!-- /capabilities:littlefs -->
