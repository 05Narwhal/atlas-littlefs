// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Mounting a littlefs image and reading it through [`FileSystem`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use atlas_fs_core::error::{CorruptKind, Error, Location, Result};
use atlas_fs_core::fs::{
    DirBatch, DirEntry, DirProgress, DirStream, EntryFlags, FileSystem, Metadata, NodeId, NodeKind,
    Stream, VolumeInfo, XattrInfo,
};
use atlas_fs_core::io::block::{BlockSource, check_range};

use crate::format::{
    F_DIR, F_REG, Geometry, MAGIC, MAX_BLOCK_SIZE, MIN_BLOCK_SIZE, NULL_BLOCK, corrupt, ctz_blocks,
    ctz_capacity, ctz_pointers, invalid, le32,
};
use crate::meta::{Block, Entry, Struct, newer, pair_ok, parse_block};

/// Most node ids handed out for one mount: a volume holds far fewer entries.
const MAX_NODES: usize = 1 << 22;
/// Most blocks of metadata kept in memory.
const CACHE_BLOCKS: usize = 2048;

/// Options for [`mount_with`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MountOptions {
    /// The block size, for an image whose first blocks do not carry a readable superblock. Found
    /// from the superblock when `None`.
    pub block_size: Option<u32>,
}

/// A mounted littlefs volume. It answers [`FileSystem`] calls, and, when it was mounted with
/// [`mount_writable`](crate::mount_writable),
/// [`FileSystemWrite`](atlas_fs_core::fs::FileSystemWrite) calls.
#[derive(Clone)]
pub struct LittleFs {
    pub(crate) inner: Arc<Inner>,
}

pub(crate) struct Inner {
    pub(crate) source: Arc<dyn BlockSource>,
    pub(crate) geo: Geometry,
    pub(crate) root: [u32; 2],
    /// A move a power cut left half done: the entry at this id of this pair is already gone.
    pub(crate) pending_move: Mutex<Option<(u32, u16)>>,
    pub(crate) cache: Mutex<HashMap<u32, Arc<Block>>>,
    nodes: Mutex<Nodes>,
    /// The write side, when mounted with [`crate::mount_writable`].
    pub(crate) write: Option<crate::write::Writer>,
}

#[derive(Default)]
struct Nodes {
    list: Vec<Node>,
    by_key: HashMap<(u64, String), u64>,
}

struct Node {
    parent: u64,
    name: String,
    kind: NodeKind,
    /// A folder's first metadata pair.
    pair: Option<[u32; 2]>,
}

/// One entry of a folder, as listed.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub name: String,
    pub entry: Entry,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Mounts the image read-only, finding the block size in the superblock.
pub fn mount(source: Arc<dyn BlockSource>) -> Result<LittleFs> {
    mount_with(source, MountOptions::default())
}

/// Mounts the image read-only with `options`.
pub fn mount_with(source: Arc<dyn BlockSource>, options: MountOptions) -> Result<LittleFs> {
    build(source, options, None)
}

pub(crate) fn build(
    source: Arc<dyn BlockSource>,
    options: MountOptions,
    write: Option<crate::write::Writer>,
) -> Result<LittleFs> {
    let (geo, _) = find_superblock(source.as_ref(), options.block_size)?;
    let mut inner = Inner {
        source,
        geo,
        root: [0, 1],
        pending_move: Mutex::new(None),
        cache: Mutex::new(HashMap::new()),
        nodes: Mutex::new(Nodes::default()),
        write,
    };
    inner.finish_mount()?;
    Ok(LittleFs {
        inner: Arc::new(inner),
    })
}

/// The superblock's geometry, and the block size it was found at.
fn find_superblock(source: &dyn BlockSource, forced: Option<u32>) -> Result<(Geometry, u32)> {
    let try_size = |bs: u32| -> Option<Geometry> {
        // Look for the pair at blocks 0 and 1 with this block size.
        let mut best: Option<(u32, Geometry)> = None;
        for blk in 0..2u64 {
            let mut data = vec![0u8; usize::try_from(bs).ok()?];
            let at = blk.checked_mul(u64::from(bs))?;
            if at.checked_add(u64::from(bs))? > source.len() {
                continue;
            }
            source.read_at(at, &mut data).ok()?;
            let Some(parsed) = parse_block(&data) else {
                continue;
            };
            let Some(geo) = superblock_of(&parsed) else {
                continue;
            };
            if geo.block_size != bs {
                continue;
            }
            if best.as_ref().is_none_or(|(rev, _)| newer(parsed.rev, *rev)) {
                best = Some((parsed.rev, geo));
            }
        }
        best.map(|(_, g)| g)
    };
    let candidates: Vec<u32> = match forced {
        Some(bs) => vec![bs],
        None => {
            // Normally block 0 names it; when block 0 is damaged the superblock of block 1 does,
            // at an offset equal to the block size, so every power of two is tried.
            let mut v = Vec::new();
            let mut head = [0u8; 44];
            if source.len() >= 44
                && source.read_at(0, &mut head).is_ok()
                && head.get(8..16) == Some(&MAGIC[..])
                && let Some(bs) = le32(&head, 24)
            {
                v.push(bs);
            }
            let mut p = MIN_BLOCK_SIZE.next_power_of_two();
            while p <= MAX_BLOCK_SIZE {
                v.push(p);
                p <<= 1;
            }
            v
        }
    };
    for bs in candidates {
        if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&bs) {
            continue;
        }
        if let Some(geo) = try_size(bs) {
            geo.check()?;
            if geo.total_bytes() > source.len() {
                return Err(corrupt(
                    Location::Unspecified,
                    CorruptKind::Truncated {
                        needed: geo.total_bytes(),
                        available: source.len(),
                    },
                ));
            }
            return Ok((geo, bs));
        }
    }
    Err(corrupt(
        Location::Block(0),
        CorruptKind::BadSignature {
            expected: u64::from_le_bytes(*MAGIC),
            found: 0,
        },
    ))
}

/// The geometry in a block's superblock entry (id 0, name `littlefs`, inline struct).
fn superblock_of(block: &Block) -> Option<Geometry> {
    let entry = block.entries.first()?;
    if entry.ftype != 0xff || entry.name.as_deref() != Some(&MAGIC[..]) {
        return None;
    }
    let Some(Struct::Inline(body)) = entry.st.as_ref() else {
        return None;
    };
    if body.len() < 24 {
        return None;
    }
    Some(Geometry {
        version: le32(body, 0)?,
        block_size: le32(body, 4)?,
        block_count: le32(body, 8)?,
        name_max: le32(body, 12)?,
        file_max: le32(body, 16)?,
        attr_max: le32(body, 20)?,
    })
}

impl Inner {
    pub(crate) fn block_bytes(&self, block: u32) -> Result<Vec<u8>> {
        if block >= self.geo.block_count {
            return Err(invalid(block, "block pointer", u64::from(block)));
        }
        let size = usize::try_from(self.geo.block_size).unwrap_or(0);
        let mut data = vec![0u8; size];
        let at = u64::from(block).saturating_mul(u64::from(self.geo.block_size));
        self.source.read_at(at, &mut data)?;
        Ok(data)
    }

    /// The current state of a metadata pair: its newer valid block.
    pub(crate) fn fetch(&self, pair: [u32; 2]) -> Result<Arc<Block>> {
        if !pair_ok(pair, self.geo.block_count) {
            return Err(invalid(
                pair[0].min(pair[1]),
                "metadata pair",
                u64::from(pair[0]),
            ));
        }
        let key = pair[0].min(pair[1]);
        if let Some(hit) = lock(&self.cache).get(&key) {
            return Ok(Arc::clone(hit));
        }
        let mut best: Option<Block> = None;
        for blk in pair {
            let Some(mut parsed) = parse_block(&self.block_bytes(blk)?) else {
                continue;
            };
            parsed.blk = blk;
            if best.as_ref().is_none_or(|b| newer(parsed.rev, b.rev)) {
                best = Some(parsed);
            }
        }
        let mut block =
            best.ok_or_else(|| invalid(pair[0], "metadata pair", u64::from(pair[0])))?;
        let pending = *lock(&self.pending_move);
        if self.write.is_none()
            && let Some((moved, id)) = pending
            && moved == key
            && usize::from(id) < block.entries.len()
        {
            block.entries.remove(usize::from(id));
        }
        let block = Arc::new(block);
        let mut cache = lock(&self.cache);
        if cache.len() >= CACHE_BLOCKS {
            cache.clear();
        }
        cache.insert(key, Arc::clone(&block));
        Ok(block)
    }

    /// Finds any half-done move. The root folder is the chain of pairs that starts at blocks 0
    /// and 1 (the superblock entry sits in its first pair).
    fn finish_mount(&mut self) -> Result<()> {
        let mut pending_move = None;
        self.fetch(self.root)?;
        // The global state is the XOR of every pair's delta along the threaded list.
        let mut gstate = [0u8; 12];
        let mut at = Some(self.root);
        let mut seen = HashSet::new();
        while let Some(p) = at {
            if p[0] == NULL_BLOCK || !seen.insert(p[0].min(p[1])) {
                break;
            }
            if seen.len() > usize::try_from(self.geo.block_count).unwrap_or(usize::MAX) {
                return Err(corrupt(
                    Location::Unspecified,
                    CorruptKind::Loop {
                        what: "metadata list",
                    },
                ));
            }
            let b = self.fetch(p)?;
            xor(&mut gstate, &b.gdelta);
            at = b.tail.map(|t| t.pair);
        }
        // The move state: tag (little-endian), then the pair.
        let tag = le32(&gstate, 0).unwrap_or(0);
        let kind = (tag >> 20) & 0x7ff;
        if kind == 0x4ff {
            let id = ((tag >> 10) & 0x3ff) as u16;
            let (a, b) = (
                le32(&gstate, 4).unwrap_or(NULL_BLOCK),
                le32(&gstate, 8).unwrap_or(NULL_BLOCK),
            );
            if pair_ok([a, b], self.geo.block_count) {
                pending_move = Some((a.min(b), id));
                *lock(&self.pending_move) = pending_move;
                lock(&self.cache).clear();
            }
        }
        let _ = pending_move;
        Ok(())
    }

    /// Every named entry of the folder starting at `pair`, following hard tails.
    pub(crate) fn list(&self, pair: [u32; 2]) -> Result<Vec<Item>> {
        let mut out = Vec::new();
        let mut at = pair;
        let mut seen = HashSet::new();
        let limit = usize::try_from(self.geo.block_count / 2).unwrap_or(usize::MAX);
        loop {
            if !seen.insert(at[0].min(at[1])) || seen.len() > limit {
                return Err(corrupt(
                    Location::Block(u64::from(at[0])),
                    CorruptKind::Loop {
                        what: "folder chain",
                    },
                ));
            }
            let block = self.fetch(at)?;
            for entry in &block.entries {
                let (Some(name), Some(_)) = (entry.name.as_ref(), entry.st.as_ref()) else {
                    continue;
                };
                if entry.ftype == 0xff || name.is_empty() {
                    continue;
                }
                out.push(Item {
                    name: String::from_utf8_lossy(name).into_owned(),
                    entry: entry.clone(),
                });
            }
            match block.tail {
                Some(t) if t.hard => at = t.pair,
                _ => break,
            }
        }
        Ok(out)
    }

    /// Moves a node to another folder and name (after a rename on disk).
    pub(crate) fn rename_node(&self, node: NodeId, parent: u64, name: &str) {
        let mut nodes = lock(&self.nodes);
        let Some(i) = usize::try_from(node.0.saturating_sub(1)).ok() else {
            return;
        };
        let old = nodes.list.get(i).map(|n| (n.parent, n.name.clone()));
        if let Some(old) = old {
            nodes.by_key.remove(&old);
            if let Some(n) = nodes.list.get_mut(i) {
                n.parent = parent;
                n.name = name.to_owned();
            }
            nodes.by_key.insert((parent, name.to_owned()), node.0);
        }
    }

    /// Forgets the name of a node that was removed.
    pub(crate) fn forget_node(&self, node: NodeId) {
        let mut nodes = lock(&self.nodes);
        let Some(i) = usize::try_from(node.0.saturating_sub(1)).ok() else {
            return;
        };
        if let Some(n) = nodes.list.get(i) {
            let key = (n.parent, n.name.clone());
            nodes.by_key.remove(&key);
        }
    }

    /// The entry called `name` in the folder starting at `pair`, without listing the folder.
    pub(crate) fn find_item(&self, pair: [u32; 2], name: &str) -> Result<Option<Item>> {
        let mut at = pair;
        let mut seen = HashSet::new();
        let limit = usize::try_from(self.geo.block_count / 2).unwrap_or(usize::MAX);
        loop {
            if !seen.insert(at[0].min(at[1])) || seen.len() > limit {
                return Err(corrupt(
                    Location::Block(u64::from(at[0])),
                    CorruptKind::Loop {
                        what: "folder chain",
                    },
                ));
            }
            let block = self.fetch(at)?;
            for entry in &block.entries {
                let (Some(raw), Some(_)) = (entry.name.as_ref(), entry.st.as_ref()) else {
                    continue;
                };
                if entry.ftype == 0xff || raw.is_empty() {
                    continue;
                }
                let hit = raw.as_slice() == name.as_bytes()
                    || (std::str::from_utf8(raw).is_err() && String::from_utf8_lossy(raw) == name);
                if hit {
                    return Ok(Some(Item {
                        name: name.to_owned(),
                        entry: entry.clone(),
                    }));
                }
            }
            match block.tail {
                Some(t) if t.hard => at = t.pair,
                _ => return Ok(None),
            }
        }
    }

    /// What a node id stands for. Id 0 is the root folder; id `n` is the `n`th interned entry.
    pub(crate) fn node(&self, node: NodeId) -> Result<NodeInfo> {
        if node.0 == 0 {
            return Ok(NodeInfo {
                parent: 0,
                name: String::new(),
                kind: NodeKind::Directory,
                pair: Some(self.root),
            });
        }
        let nodes = lock(&self.nodes);
        let n = usize::try_from(node.0.saturating_sub(1))
            .ok()
            .and_then(|i| nodes.list.get(i))
            .ok_or(Error::NotFound { node: node.0 })?;
        Ok(NodeInfo {
            parent: n.parent,
            name: n.name.clone(),
            kind: n.kind,
            pair: n.pair,
        })
    }

    pub(crate) fn intern(&self, parent: u64, item: &Item) -> Result<NodeId> {
        let mut nodes = lock(&self.nodes);
        if let Some(&id) = nodes.by_key.get(&(parent, item.name.clone())) {
            return Ok(NodeId(id));
        }
        if nodes.list.len() >= MAX_NODES {
            return Err(Error::unsupported("more entries than one mount tracks"));
        }
        let pair = match item.entry.st {
            Some(Struct::Dir(p)) => Some(p),
            _ => None,
        };
        nodes.list.push(Node {
            parent,
            name: item.name.clone(),
            kind: kind_of(&item.entry),
            pair,
        });
        let id = u64::try_from(nodes.list.len()).unwrap_or(u64::MAX);
        nodes.by_key.insert((parent, item.name.clone()), id);
        Ok(NodeId(id))
    }

    /// The entry a node names, found by its name in its folder.
    pub(crate) fn entry_of(&self, node: NodeId) -> Result<Item> {
        let info = self.node(node)?;
        let parent = self.node(NodeId(info.parent))?;
        let pair = parent
            .pair
            .ok_or(Error::NotADirectory { node: info.parent })?;
        self.find_item(pair, &info.name)?
            .ok_or(Error::NotFound { node: node.0 })
    }

    /// Where the data of a node's file lives.
    fn data_of(&self, node: NodeId) -> Result<FileData> {
        let info = self.node(node)?;
        if info.kind == NodeKind::Directory {
            return Err(Error::IsADirectory { node: node.0 });
        }
        match self.entry_of(node)?.entry.st {
            Some(Struct::Inline(bytes)) => Ok(FileData::Inline(bytes)),
            Some(Struct::Ctz { head, size }) => {
                if u64::from(size) > u64::from(self.geo.file_max) {
                    return Err(invalid(head, "file size", u64::from(size)));
                }
                if size > 0 && head >= self.geo.block_count {
                    return Err(invalid(head, "file head", u64::from(head)));
                }
                Ok(FileData::Ctz { head, size })
            }
            _ => Err(Error::NoSuchStream { node: node.0 }),
        }
    }
}

pub(crate) struct NodeInfo {
    pub parent: u64,
    pub name: String,
    pub kind: NodeKind,
    pub pair: Option<[u32; 2]>,
}

enum FileData {
    Inline(Vec<u8>),
    Ctz { head: u32, size: u32 },
}

fn xor(into: &mut [u8; 12], other: &[u8; 12]) {
    for (a, b) in into.iter_mut().zip(other) {
        *a ^= b;
    }
}

pub(crate) fn kind_of(e: &Entry) -> NodeKind {
    match e.ftype {
        F_DIR => NodeKind::Directory,
        F_REG => NodeKind::File,
        _ => NodeKind::Other,
    }
}

fn size_of(e: &Entry) -> Option<u64> {
    match &e.st {
        Some(Struct::Inline(b)) => u64::try_from(b.len()).ok(),
        Some(Struct::Ctz { size, .. }) => Some(u64::from(*size)),
        _ => None,
    }
}

/// A file's content as a [`BlockSource`].
struct LfsFile {
    inner: Arc<Inner>,
    data: FileData,
    /// Blocks of the CTZ list already found: index in the list to block number.
    known: Mutex<BTreeMap<u64, u32>>,
}

impl LfsFile {
    fn size(&self) -> u64 {
        match &self.data {
            FileData::Inline(b) => u64::try_from(b.len()).unwrap_or(0),
            FileData::Ctz { size, .. } => u64::from(*size),
        }
    }

    /// The block number of block `index` of the list, walking the skip pointers back from the head
    /// or from the nearest later block already seen.
    fn block_at(&self, head: u32, count: u64, index: u64) -> Result<u32> {
        let (mut j, mut blk) = {
            let known = lock(&self.known);
            match known.range(index..).next() {
                Some((&j, &b)) => (j, b),
                None => (count.saturating_sub(1), head),
            }
        };
        while j > index {
            let gap = j.saturating_sub(index);
            let x = (63u32.saturating_sub(gap.leading_zeros())).min(j.trailing_zeros());
            let raw = self
                .inner
                .block_bytes_range(blk, u64::from(x).saturating_mul(4), 4)?;
            let next = le32(&raw, 0).unwrap_or(NULL_BLOCK);
            if next >= self.inner.geo.block_count {
                return Err(invalid(blk, "skip pointer", u64::from(next)));
            }
            j = j.saturating_sub(1u64 << x);
            blk = next;
            lock(&self.known).insert(j, blk);
        }
        Ok(blk)
    }
}

impl Inner {
    pub(crate) fn block_bytes_range(&self, block: u32, off: u64, len: usize) -> Result<Vec<u8>> {
        if block >= self.geo.block_count {
            return Err(invalid(block, "block pointer", u64::from(block)));
        }
        let at = u64::from(block)
            .saturating_mul(u64::from(self.geo.block_size))
            .saturating_add(off);
        let mut out = vec![0u8; len];
        self.source.read_at(at, &mut out)?;
        Ok(out)
    }
}

impl BlockSource for LfsFile {
    fn len(&self) -> u64 {
        self.size()
    }

    fn sector_size(&self) -> u32 {
        512
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.size())?;
        match &self.data {
            FileData::Inline(bytes) => {
                let start = usize::try_from(offset).unwrap_or(usize::MAX);
                let src = bytes
                    .get(start..start.saturating_add(buf.len()))
                    .unwrap_or(&[]);
                buf.copy_from_slice(src);
                Ok(())
            }
            FileData::Ctz { head, size } => {
                let bs = self.inner.geo.block_size;
                let count = ctz_blocks(u64::from(*size), bs);
                let mut done = 0usize;
                let mut pos = offset;
                while done < buf.len() {
                    // The block holding byte `pos`: the smallest n whose capacity exceeds it.
                    let (mut lo, mut hi) = (1u64, count);
                    while lo < hi {
                        let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
                        if ctz_capacity(mid, bs) > pos {
                            hi = mid;
                        } else {
                            lo = mid.saturating_add(1);
                        }
                    }
                    let index = lo.saturating_sub(1);
                    let skip = u64::from(ctz_pointers(index)).saturating_mul(4);
                    let in_block = pos.saturating_sub(ctz_capacity(index, bs));
                    let room = u64::from(bs).saturating_sub(skip).saturating_sub(in_block);
                    let want = u64::try_from(buf.len().saturating_sub(done)).unwrap_or(u64::MAX);
                    let n = usize::try_from(room.min(want)).unwrap_or(0);
                    if n == 0 {
                        return Err(invalid(*head, "file size", u64::from(*size)));
                    }
                    let blk = self.block_at(*head, count, index)?;
                    let chunk =
                        self.inner
                            .block_bytes_range(blk, skip.saturating_add(in_block), n)?;
                    let end = done.saturating_add(n);
                    buf.get_mut(done..end)
                        .ok_or(Error::OutOfBounds {
                            offset,
                            len: want,
                            size: self.size(),
                        })?
                        .copy_from_slice(&chunk);
                    done = end;
                    pos = pos.saturating_add(u64::try_from(n).unwrap_or(0));
                }
                Ok(())
            }
        }
    }
}

struct LfsDir {
    items: std::vec::IntoIter<(String, NodeId, NodeKind, Option<u64>)>,
}

impl DirStream for LfsDir {
    fn next_batch(&mut self, out: &mut DirBatch, max: usize) -> Result<DirProgress> {
        let mut added = 0usize;
        while added < max {
            let Some((name, node, kind, size)) = self.items.next() else {
                return Ok(DirProgress::Done);
            };
            out.push(DirEntry {
                node,
                name: &name,
                kind,
                size,
                resource_size: None,
                modified: None,
                flags: EntryFlags::EMPTY,
            });
            added = added.saturating_add(1);
        }
        Ok(DirProgress::More)
    }
}

impl LittleFs {
    /// The volume's format-time settings.
    pub fn geometry(&self) -> Geometry {
        self.inner.geo
    }
}

impl FileSystem for LittleFs {
    fn capabilities(&self) -> Option<&'static atlas_fs_core::capability::Capabilities> {
        crate::CAPABILITIES.first()
    }

    /// A littlefs volume is mountable for writing in every state: its own copy-on-write design
    /// leaves no state that forbids it, and a move or pair list a power cut left half done is
    /// finished when the write mount opens. Only a volume past the writer's block limit is not
    /// writable, which is a limit and not a state (no verdict then).
    fn health(&self) -> atlas_fs_core::fs::VolumeHealth {
        if self.inner.geo.block_count > crate::write::MAX_WRITE_BLOCKS {
            atlas_fs_core::fs::VolumeHealth::unknown()
        } else {
            atlas_fs_core::fs::VolumeHealth::clean()
        }
    }

    fn writer(&self) -> Option<&dyn atlas_fs_core::fs::FileSystemWrite> {
        self.inner
            .write
            .as_ref()
            .map(|_| self as &dyn atlas_fs_core::fs::FileSystemWrite)
    }

    fn info(&self) -> VolumeInfo {
        // The format is "littlefs" (the name the app lists writable formats by); the version is
        // the volume's name, as littlefs has no label.
        let mut info = VolumeInfo::new(if self.inner.geo.version & 0xffff == 0 {
            "littlefs 2.0"
        } else {
            "littlefs 2.1"
        });
        info.format = Some("littlefs");
        info.total_bytes = Some(self.inner.geo.total_bytes());
        info
    }

    fn root(&self) -> NodeId {
        NodeId(0)
    }

    fn metadata(&self, node: NodeId) -> Result<Metadata> {
        let info = self.inner.node(node)?;
        let size = if node.0 == 0 {
            None
        } else {
            size_of(&self.inner.entry_of(node)?.entry)
        };
        Ok(Metadata {
            node,
            kind: info.kind,
            size: if info.kind == NodeKind::Directory {
                None
            } else {
                size
            },
            resource_size: None,
            created: None,
            modified: None,
            accessed: None,
            flags: EntryFlags::EMPTY,
            link_target: None,
            finder_codes: None,
            owner: None,
            attributes: None,
            finder_info: None,
        })
    }

    fn lookup(&self, dir: NodeId, name: &str) -> Result<Option<NodeId>> {
        let info = self.inner.node(dir)?;
        let pair = info.pair.ok_or(Error::NotADirectory { node: dir.0 })?;
        match self.inner.find_item(pair, name)? {
            Some(item) => Ok(Some(self.inner.intern(dir.0, &item)?)),
            None => Ok(None),
        }
    }

    fn read_dir(&self, dir: NodeId) -> Result<Box<dyn DirStream>> {
        let info = self.inner.node(dir)?;
        let pair = info.pair.ok_or(Error::NotADirectory { node: dir.0 })?;
        let mut rows = Vec::new();
        for item in self.inner.list(pair)? {
            let node = self.inner.intern(dir.0, &item)?;
            rows.push((
                item.name.clone(),
                node,
                kind_of(&item.entry),
                if item.entry.ftype == F_REG {
                    size_of(&item.entry)
                } else {
                    None
                },
            ));
        }
        Ok(Box::new(LfsDir {
            items: rows.into_iter(),
        }))
    }

    fn open(&self, node: NodeId, stream: Stream) -> Result<Arc<dyn BlockSource>> {
        if stream == Stream::Resource {
            return Err(Error::NoSuchStream { node: node.0 });
        }
        let data = self.inner.data_of(node)?;
        Ok(Arc::new(LfsFile {
            inner: Arc::clone(&self.inner),
            data,
            known: Mutex::new(BTreeMap::new()),
        }))
    }

    fn xattrs(&self, node: NodeId) -> Result<Vec<XattrInfo>> {
        if node.0 == 0 {
            return Ok(Vec::new());
        }
        let item = self.inner.entry_of(node)?;
        Ok(item
            .entry
            .attrs
            .iter()
            .map(|(k, v)| XattrInfo {
                name: attr_name(*k),
                size: v.len() as u64,
            })
            .collect())
    }

    fn read_xattr(&self, node: NodeId, name: &str, max: usize) -> Result<Option<Vec<u8>>> {
        if node.0 == 0 {
            return Ok(None);
        }
        let item = self.inner.entry_of(node)?;
        for (k, v) in &item.entry.attrs {
            if attr_name(*k) == name {
                if v.len() > max {
                    return Err(Error::unsupported("an attribute longer than the limit"));
                }
                return Ok(Some(v.clone()));
            }
        }
        Ok(None)
    }
}

/// The name a user attribute of type `kind` shows under.
pub fn attr_name(kind: u8) -> String {
    format!("littlefs.0x{kind:02x}")
}
