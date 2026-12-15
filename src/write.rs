// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Writing: every change to a metadata pair is one whole block, written to the pair's older block
//! with the revision count one higher (so a cut leaves either the old pair or the new one), and a
//! change that needs two pairs is ordered so that the first write is invisible until the second.
//!
//! There is no free map on disk: a block is free when no pair and no file reaches it, so nothing
//! can leak. The writer keeps a bitmap of the blocks in use, found by walking the volume at mount.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};

use atlas_fs_core::error::{Error, Result};
use atlas_fs_core::fs::{
    CheckReport, FileSystemWrite, NewTimes, NodeId, NodeKind, ProblemKind, WriteSupport,
};
use atlas_fs_core::io::block::BlockTarget;

use crate::format::{
    F_DIR, F_REG, ID_NONE, NULL_BLOCK, T_CREATE, T_CTZSTRUCT, T_DIRSTRUCT, T_INLINESTRUCT,
    T_MOVESTATE, T_NAME_SUPERBLOCK, corrupt, crc32_update, ctz_blocks, ctz_capacity, ctz_pointers,
    invalid, le32,
};
use crate::meta::{Block, Entry, Struct, Tail, pair_ok};
use crate::read::{Inner, LittleFs, MountOptions, build, lock};

/// The sync bit of the global state: the list of pairs may hold a pair nothing refers to.
const SYNC: u32 = 1 << 31;
/// Most blocks a writable volume may have (the used-block bitmap is one bit each).
pub(crate) const MAX_WRITE_BLOCKS: u32 = 1 << 26;
/// Most data a tag can carry.
const MAX_TAG_DATA: usize = 0x3fe;

/// The write side of a mounted volume.
pub(crate) struct Writer {
    target: Arc<dyn BlockTarget>,
    state: Mutex<WState>,
}

struct WState {
    used: Vec<u64>,
    free: u64,
    cursor: u32,
    /// An operation failed half way: the bitmap is rebuilt before the next one.
    stale: bool,
}

/// A pair being edited: its blocks as they will be, and as they are (`None` for a new pair).
struct Model {
    pair: [u32; 2],
    blk: Block,
    orig: Option<Arc<Block>>,
}

/// littlefs's order of names: the common bytes decide, and a name that continues another sorts
/// before it (`aa`, `abc`, `ab`, `a`: measured with the reference implementation).
fn name_cmp(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    let n = a.len().min(b.len());
    match a.get(..n).cmp(&b.get(..n)) {
        std::cmp::Ordering::Equal => b.len().cmp(&a.len()),
        other => other,
    }
}

fn key(pair: [u32; 2]) -> u32 {
    pair[0].min(pair[1])
}

fn same_content(a: &Block, b: &Block) -> bool {
    a.entries == b.entries && a.tail == b.tail && a.gdelta == b.gdelta
}

fn tag(ty: u16, id: u16, size: usize) -> u32 {
    (u32::from(ty) << 20) | (u32::from(id) << 10) | u32::try_from(size).unwrap_or(0)
}

struct Out {
    buf: Vec<u8>,
    ptag: u32,
}

impl Out {
    fn push(&mut self, t: u32, data: &[u8]) -> Option<()> {
        if data.len() > MAX_TAG_DATA {
            return None;
        }
        self.buf.extend_from_slice(&(t ^ self.ptag).to_be_bytes());
        self.buf.extend_from_slice(data);
        self.ptag = t;
        Some(())
    }
}

fn pair_bytes(a: u32, b: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&a.to_le_bytes());
    out[4..].copy_from_slice(&b.to_le_bytes());
    out
}

/// The bytes one entry takes in a commit.
#[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
fn entry_size(e: &Entry) -> usize {
    let mut n = 4usize;
    if let Some(name) = &e.name {
        n += 4 + name.len();
    }
    n += match &e.st {
        Some(Struct::Dir(_) | Struct::Ctz { .. }) => 12,
        Some(Struct::Inline(b)) => 4 + b.len(),
        None => 0,
    };
    for (_, v) in &e.attrs {
        n += 4 + v.len();
    }
    n
}

/// One block's bytes: the revision, one commit holding the whole pair, and `0xff` to the end.
/// `None` when the pair does not fit the block.
pub(crate) fn serialize(bs: usize, rev: u32, blk: &Block) -> Option<Vec<u8>> {
    let mut out = Out {
        buf: Vec::with_capacity(bs),
        ptag: 0xffff_ffff,
    };
    out.buf.extend_from_slice(&rev.to_le_bytes());
    for (i, e) in blk.entries.iter().enumerate() {
        let id = u16::try_from(i).ok()?;
        // The superblock entry has no create tag (a tag past the count makes the entry), as in
        // every volume the reference makes: Disk Atlas's probe looks for that first tag.
        if e.ftype != 0xff {
            out.push(tag(T_CREATE, id, 0), &[])?;
        }
        if let Some(name) = &e.name {
            let ty = if e.ftype == 0xff {
                T_NAME_SUPERBLOCK
            } else {
                u16::from(e.ftype)
            };
            out.push(tag(ty, id, name.len()), name)?;
        }
        match &e.st {
            Some(Struct::Dir(p)) => out.push(tag(T_DIRSTRUCT, id, 8), &pair_bytes(p[0], p[1]))?,
            Some(Struct::Inline(b)) => out.push(tag(T_INLINESTRUCT, id, b.len()), b)?,
            Some(Struct::Ctz { head, size }) => {
                out.push(tag(T_CTZSTRUCT, id, 8), &pair_bytes(*head, *size))?;
            }
            None => {}
        }
        for (kind, v) in &e.attrs {
            out.push(tag(0x300 | u16::from(*kind), id, v.len()), v)?;
        }
    }
    if let Some(t) = blk.tail {
        out.push(
            tag(0x600 | u16::from(t.hard), ID_NONE, 8),
            &pair_bytes(t.pair[0], t.pair[1]),
        )?;
    }
    if blk.gdelta != [0u8; 12] {
        out.push(tag(T_MOVESTATE, ID_NONE, 12), &blk.gdelta)?;
    }
    // The CRC tag: its length runs to the block end, up to what a tag can say.
    let off = out.buf.len();
    let room = bs.checked_sub(off.checked_add(4)?)?;
    if room < 4 {
        return None;
    }
    let pad = room.min(0x3fe);
    let t = tag(0x500, ID_NONE, pad);
    out.buf.extend_from_slice(&(t ^ out.ptag).to_be_bytes());
    let crc = crc32_update(0xffff_ffff, &out.buf);
    out.buf.extend_from_slice(&crc.to_le_bytes());
    out.buf.resize(bs, 0xff);
    Some(out.buf)
}

fn set_sync(delta: &mut [u8; 12]) {
    delta[3] ^= 0x80;
}

fn xor12(a: &mut [u8; 12], b: &[u8; 12]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x ^= y;
    }
}

fn move_delta(id: u16, pair: [u32; 2]) -> [u8; 12] {
    let word = (0x4ffu32 << 20) | (u32::from(id) << 10);
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(&word.to_le_bytes());
    out[4..].copy_from_slice(&pair_bytes(pair[0], pair[1]));
    out
}

fn no_space(needed: u64, free: u64, what: &'static str) -> Error {
    Error::NoSpace { needed, free, what }
}

impl WState {
    fn is_used(&self, b: u32) -> bool {
        let (w, bit) = ((b / 64) as usize, b % 64);
        self.used.get(w).is_some_and(|x| x >> bit & 1 == 1)
    }

    fn set(&mut self, b: u32, on: bool) -> bool {
        let (w, bit) = ((b / 64) as usize, b % 64);
        let Some(x) = self.used.get_mut(w) else {
            return false;
        };
        let was = *x >> bit & 1 == 1;
        if on {
            *x |= 1 << bit;
        } else {
            *x &= !(1 << bit);
        }
        if was != on {
            if on {
                self.free = self.free.saturating_sub(1);
            } else {
                self.free = self.free.saturating_add(1);
            }
        }
        was
    }
}

/// What one walk of the volume found.
struct Scan {
    state: WState,
    problems: Vec<(ProblemKind, String)>,
    checked: u64,
}

impl Inner {
    fn writer(&self) -> Result<&Writer> {
        self.write.as_ref().ok_or_else(|| Error::ReadOnly {
            reason: "the volume is not mounted writable".into(),
        })
    }

    fn bs(&self) -> usize {
        usize::try_from(self.geo.block_size).unwrap_or(0)
    }

    fn inline_max(&self) -> usize {
        (self.bs() / 8).min(512)
    }

    // --- walking ---------------------------------------------------------------------------

    /// Marks the blocks of a CTZ list.
    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn mark_ctz(
        &self,
        st: &mut WState,
        head: u32,
        size: u32,
        problems: &mut Vec<(ProblemKind, String)>,
    ) -> Result<()> {
        let n = ctz_blocks(u64::from(size), self.geo.block_size);
        if n > u64::from(self.geo.block_count) {
            return Err(invalid(head, "file size", u64::from(size)));
        }
        let mut blk = head;
        for idx in (0..n).rev() {
            if blk >= self.geo.block_count {
                return Err(invalid(blk, "file block", u64::from(blk)));
            }
            if st.set(blk, true) {
                problems.push((ProblemKind::Damage, format!("block {blk} is used twice")));
            }
            if idx > 0 {
                let raw = self.block_bytes_range(blk, 0, 4)?;
                blk = le32(&raw, 0).unwrap_or(NULL_BLOCK);
            }
        }
        Ok(())
    }

    /// The pairs of the threaded list from the root, and the global state they add up to.
    fn thread(&self) -> Result<(Vec<[u32; 2]>, [u8; 12])> {
        let mut list = Vec::new();
        let mut seen = HashSet::new();
        let mut g = [0u8; 12];
        let mut at = Some(self.root);
        while let Some(p) = at {
            if !pair_ok(p, self.geo.block_count) || !seen.insert(key(p)) {
                break;
            }
            let b = self.fetch(p)?;
            xor12(&mut g, &b.gdelta);
            list.push(p);
            at = b.tail.map(|t| t.pair);
        }
        Ok((list, g))
    }

    /// Every pair some folder reaches (the folders' own chains included).
    fn tree_pairs(&self) -> Result<HashSet<u32>> {
        let mut set = HashSet::new();
        let mut stack = vec![self.root];
        while let Some(first) = stack.pop() {
            let mut at = first;
            loop {
                if !pair_ok(at, self.geo.block_count) || !set.insert(key(at)) {
                    break;
                }
                let b = self.fetch(at)?;
                for e in &b.entries {
                    if let Some(Struct::Dir(p)) = e.st {
                        stack.push(p);
                    }
                }
                match b.tail {
                    Some(t) if t.hard => at = t.pair,
                    _ => break,
                }
            }
        }
        Ok(set)
    }

    /// Walks the whole volume: the blocks in use, and what is wrong.
    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn scan(&self) -> Result<Scan> {
        let words = usize::try_from(self.geo.block_count.div_ceil(64)).unwrap_or(0);
        let mut st = WState {
            used: vec![0u64; words],
            free: u64::from(self.geo.block_count),
            cursor: 2,
            stale: false,
        };
        let mut problems = Vec::new();
        let mut checked = 0u64;
        let mut tree = HashSet::new();
        let mut stack = vec![self.root];
        while let Some(first) = stack.pop() {
            let mut at = first;
            let mut names: HashSet<Vec<u8>> = HashSet::new();
            let mut previous: Option<Vec<u8>> = None;
            loop {
                if !pair_ok(at, self.geo.block_count) {
                    problems.push((
                        ProblemKind::Damage,
                        format!("a pair pointer {at:?} is outside the volume"),
                    ));
                    break;
                }
                if !tree.insert(key(at)) {
                    problems.push((ProblemKind::Damage, format!("pair {at:?} is reached twice")));
                    break;
                }
                for b in at {
                    if st.set(b, true) {
                        problems.push((ProblemKind::Damage, format!("block {b} is used twice")));
                    }
                }
                let b = self.fetch(at)?;
                for (i, e) in b.entries.iter().enumerate() {
                    if e.ftype == 0xff {
                        continue;
                    }
                    checked += 1;
                    let label = e
                        .name
                        .as_ref()
                        .map_or_else(String::new, |n| String::from_utf8_lossy(n).into_owned());
                    let Some(name) = e.name.clone() else {
                        problems.push((
                            ProblemKind::Damage,
                            format!("pair {at:?} id {i} has no name"),
                        ));
                        continue;
                    };
                    if name.len() > self.geo.name_max as usize {
                        problems.push((
                            ProblemKind::Damage,
                            format!("\"{label}\" is longer than the volume's name limit"),
                        ));
                    }
                    // littlefs finds a name by its place in the order, across the pairs of a folder.
                    if previous
                        .as_ref()
                        .is_some_and(|p| name_cmp(p, &name).is_gt())
                    {
                        problems.push((
                            ProblemKind::Damage,
                            format!("\"{label}\" is out of order in its folder"),
                        ));
                    }
                    previous = Some(name.clone());
                    if !names.insert(name) {
                        problems.push((
                            ProblemKind::Damage,
                            format!("\"{label}\" appears twice in a folder"),
                        ));
                    }
                    match (e.ftype, &e.st) {
                        (F_DIR, Some(Struct::Dir(p))) => {
                            if pair_ok(*p, self.geo.block_count) {
                                stack.push(*p);
                            } else {
                                problems.push((
                                    ProblemKind::Damage,
                                    format!("\"{label}\" points at a pair outside the volume"),
                                ));
                            }
                        }
                        (F_REG, Some(Struct::Inline(_))) => {}
                        (F_REG, Some(Struct::Ctz { head, size })) => {
                            if *size > self.geo.file_max {
                                problems.push((
                                    ProblemKind::Damage,
                                    format!("\"{label}\" is larger than the volume's file limit"),
                                ));
                            } else if let Err(e) =
                                self.mark_ctz(&mut st, *head, *size, &mut problems)
                            {
                                problems.push((ProblemKind::Damage, format!("\"{label}\": {e}")));
                            }
                        }
                        _ => problems.push((
                            ProblemKind::Damage,
                            format!("\"{label}\" has a type that does not match its data"),
                        )),
                    }
                }
                match b.tail {
                    Some(t) if t.hard => at = t.pair,
                    _ => break,
                }
            }
        }
        let (list, gstate) = self.thread()?;
        let sync = le32(&gstate, 0).unwrap_or(0) & SYNC != 0;
        let mut in_list = HashSet::new();
        for p in &list {
            in_list.insert(key(*p));
            for b in *p {
                // A pair only the list reaches is an orphan: its blocks stay in use until it is dropped.
                st.set(b, true);
            }
        }
        for p in &list {
            if !tree.contains(&key(*p)) {
                let kind = if sync {
                    ProblemKind::Leftover
                } else {
                    ProblemKind::Damage
                };
                problems.push((
                    kind,
                    format!("pair {p:?} is in the list of pairs but no folder reaches it"),
                ));
            }
        }
        for k in &tree {
            if !in_list.contains(k) {
                problems.push((
                    ProblemKind::Damage,
                    format!("a folder's pair at block {k} is missing from the list of pairs"),
                ));
            }
        }
        let tag = le32(&gstate, 0).unwrap_or(0) & !SYNC;
        if tag != 0 {
            problems.push((ProblemKind::Leftover, "a move was left half done".into()));
        }
        if sync {
            problems.push((
                ProblemKind::Leftover,
                "the list of pairs is marked for checking".into(),
            ));
        }
        Ok(Scan {
            state: st,
            problems,
            checked,
        })
    }

    // --- writing one pair ------------------------------------------------------------------

    fn write_block(&self, block: u32, bytes: &[u8]) -> Result<()> {
        let at = u64::from(block).saturating_mul(u64::from(self.geo.block_size));
        self.writer()?.target.write_at(at, bytes)
    }

    fn cache_put(&self, pair: [u32; 2], blk: Block) -> Arc<Block> {
        let blk = Arc::new(blk);
        let mut cache = lock(&self.cache);
        cache.insert(key(pair), Arc::clone(&blk));
        blk
    }

    /// Replaces the pair's content: a whole block into its older block, revision one higher.
    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn put(&self, pair: [u32; 2], cur: &Block, mut nb: Block) -> Result<Arc<Block>> {
        nb.rev = cur.rev.wrapping_add(1);
        let alt = if pair[0] == cur.blk { pair[1] } else { pair[0] };
        let bytes = serialize(self.bs(), nb.rev, &nb)
            .ok_or_else(|| Error::unsupported("a folder entry that does not fit a block"))?;
        nb.blk = alt;
        nb.end = bytes.len();
        // Forget the cached state first: a failed write leaves the old block current.
        lock(&self.cache).remove(&key(pair));
        self.write_block(alt, &bytes)?;
        Ok(self.cache_put(pair, nb))
    }

    /// Writes a new pair: the second block is wiped so that old content cannot pass for a newer
    /// revision, then the first holds the pair.
    fn put_new(&self, pair: [u32; 2], mut nb: Block) -> Result<()> {
        nb.rev = 1;
        let bytes = serialize(self.bs(), nb.rev, &nb)
            .ok_or_else(|| Error::unsupported("a folder entry that does not fit a block"))?;
        nb.blk = pair[0];
        nb.end = bytes.len();
        lock(&self.cache).remove(&key(pair));
        self.write_block(pair[1], &vec![0xffu8; self.bs()])?;
        self.write_block(pair[0], &bytes)?;
        self.cache_put(pair, nb);
        Ok(())
    }

    // --- allocation ------------------------------------------------------------------------

    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn alloc(&self, w: &mut WState) -> Result<u32> {
        let n = self.geo.block_count;
        for i in 0..n {
            let b = w.cursor.wrapping_add(i) % n;
            if b >= 2 && !w.is_used(b) {
                w.set(b, true);
                w.cursor = b.wrapping_add(1);
                return Ok(b);
            }
        }
        Err(no_space(1, 0, "volume full"))
    }

    fn alloc_pair(&self, w: &mut WState) -> Result<[u32; 2]> {
        if w.free < 2 {
            return Err(no_space(2, w.free, "volume full"));
        }
        let a = self.alloc(w)?;
        let b = self.alloc(w)?;
        Ok([a, b])
    }

    fn free_ctz(&self, w: &mut WState, head: u32, size: u32) {
        let n = ctz_blocks(u64::from(size), self.geo.block_size);
        let mut blk = head;
        for idx in (0..n).rev() {
            if blk >= self.geo.block_count {
                w.stale = true;
                return;
            }
            let next = if idx > 0 {
                self.block_bytes_range(blk, 0, 4)
                    .ok()
                    .and_then(|r| le32(&r, 0))
            } else {
                None
            };
            w.set(blk, false);
            match next {
                Some(nx) => blk = nx,
                None if idx > 0 => {
                    w.stale = true;
                    return;
                }
                None => {}
            }
        }
    }

    fn free_struct(&self, w: &mut WState, st: Option<&Struct>) {
        match st {
            Some(Struct::Ctz { head, size }) => self.free_ctz(w, *head, *size),
            Some(Struct::Dir(p)) => {
                for b in *p {
                    w.set(b, false);
                }
            }
            _ => {}
        }
    }

    // --- chains of pairs -------------------------------------------------------------------

    fn models(&self, first: [u32; 2]) -> Result<Vec<Model>> {
        let mut out = Vec::new();
        let mut at = first;
        let limit = usize::try_from(self.geo.block_count / 2).unwrap_or(usize::MAX);
        loop {
            let b = self.fetch(at)?;
            out.push(Model {
                pair: at,
                blk: (*b).clone(),
                orig: Some(Arc::clone(&b)),
            });
            match b.tail {
                Some(t) if t.hard && pair_ok(t.pair, self.geo.block_count) && out.len() < limit => {
                    at = t.pair;
                }
                _ => break,
            }
        }
        Ok(out)
    }

    /// Splits every pair that no longer fits its block.
    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn fit(&self, w: &mut WState, models: &mut Vec<Model>) -> Result<()> {
        let bs = self.bs();
        let mut i = 0;
        while i < models.len() {
            let fits = models
                .get(i)
                .is_some_and(|m| serialize(bs, 0, &m.blk).is_some());
            if fits {
                i += 1;
                continue;
            }
            let right_pair = self.alloc_pair(w)?;
            let Some(m) = models.get_mut(i) else {
                break;
            };
            if m.blk.entries.len() < 2 {
                return Err(Error::InvalidName {
                    reason: "too long for this volume's block size".into(),
                });
            }
            let total: usize = m.blk.entries.iter().map(entry_size).sum();
            let mut acc = 0usize;
            let mut at = 1usize;
            for (j, e) in m.blk.entries.iter().enumerate() {
                acc += entry_size(e);
                if acc * 2 >= total {
                    at = j + 1;
                    break;
                }
            }
            let at = at.clamp(1, m.blk.entries.len() - 1);
            let right_entries = m.blk.entries.split_off(at);
            let right = Block {
                rev: 0,
                blk: 0,
                entries: right_entries,
                tail: m.blk.tail,
                gdelta: [0; 12],
                end: 0,
            };
            m.blk.tail = Some(Tail {
                hard: true,
                pair: right_pair,
            });
            models.insert(
                i + 1,
                Model {
                    pair: right_pair,
                    blk: right,
                    orig: None,
                },
            );
        }
        Ok(())
    }

    /// Writes what changed, last pair first, so that the pair that publishes the others goes last.
    fn write_models(&self, models: &[Model]) -> Result<()> {
        for m in models.iter().rev() {
            match &m.orig {
                None => self.put_new(m.pair, m.blk.clone())?,
                Some(o) => {
                    if !same_content(o, &m.blk) {
                        self.put(m.pair, o, m.blk.clone())?;
                    }
                }
            }
        }
        Ok(())
    }

    fn find_in(models: &[Model], name: &[u8]) -> Option<(usize, usize)> {
        for (pi, m) in models.iter().enumerate() {
            for (ei, e) in m.blk.entries.iter().enumerate() {
                if e.ftype != 0xff && e.name.as_deref() == Some(name) {
                    return Some((pi, ei));
                }
            }
        }
        None
    }

    /// Puts `entry` where the names stay in order inside the pair (the superblock stays first).
    fn insert_sorted(blk: &mut Block, entry: Entry) {
        let name = entry.name.clone().unwrap_or_default();
        let pos = blk
            .entries
            .iter()
            .position(|e| {
                e.ftype != 0xff
                    && e.name
                        .as_deref()
                        .is_some_and(|n| name_cmp(n, &name).is_gt())
            })
            .unwrap_or(blk.entries.len());
        blk.entries.insert(pos, entry);
    }

    /// Changes one pair with `f` and writes it, splitting it when the change no longer fits (a
    /// tail or a global-state delta takes room too).
    fn edit_pair(
        &self,
        w: &mut WState,
        pair: [u32; 2],
        cur: &Arc<Block>,
        f: impl FnOnce(&mut Block),
    ) -> Result<()> {
        let mut blk = (**cur).clone();
        f(&mut blk);
        let mut models = vec![Model {
            pair,
            blk,
            orig: Some(Arc::clone(cur)),
        }];
        self.fit(w, &mut models)?;
        self.write_models(&models)
    }

    /// The pairs of a folder's chain, as cached.
    fn chain_arcs(&self, first: [u32; 2]) -> Result<Vec<([u32; 2], Arc<Block>)>> {
        let mut out = Vec::new();
        let mut at = first;
        let limit = usize::try_from(self.geo.block_count / 2).unwrap_or(usize::MAX);
        loop {
            let b = self.fetch(at)?;
            let next = b.tail;
            out.push((at, b));
            match next {
                Some(t) if t.hard && pair_ok(t.pair, self.geo.block_count) && out.len() < limit => {
                    at = t.pair;
                }
                _ => return Ok(out),
            }
        }
    }

    /// The pair of a chain a new name belongs in: the first whose last name is above it, else the
    /// last. (littlefs looks a name up by its place in the order, so the pairs must be in order.)
    fn target_index(arcs: &[([u32; 2], Arc<Block>)], name: &[u8]) -> usize {
        for (i, (_, b)) in arcs.iter().enumerate() {
            let last = b
                .entries
                .iter()
                .rev()
                .find(|e| e.ftype != 0xff)
                .and_then(|e| e.name.as_deref());
            if last.is_some_and(|l| name_cmp(name, l).is_lt()) {
                return i;
            }
        }
        arcs.len().saturating_sub(1)
    }

    /// Drops the empty pairs of a folder's chain (never the first).
    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn compact(&self, w: &mut WState, first: [u32; 2]) -> Result<()> {
        loop {
            let models = self.models(first)?;
            // A folder's first pair is never dropped (the parent points at it), and the reference
            // implementation misreads a folder whose first pair is empty but has a tail: the next
            // pair's content moves up into it, in one commit.
            if let (Some(head), Some(next)) = (models.first(), models.get(1))
                && head.blk.entries.is_empty()
                && let Some(orig) = &head.orig
            {
                let mut nb = head.blk.clone();
                nb.entries = next.blk.entries.clone();
                nb.tail = next.blk.tail;
                xor12(&mut nb.gdelta, &next.blk.gdelta);
                self.put(head.pair, orig, nb)?;
                for b in next.pair {
                    w.set(b, false);
                }
                continue;
            }
            let Some(j) = models
                .iter()
                .enumerate()
                .skip(1)
                .find(|(_, m)| m.blk.entries.is_empty())
                .map(|(j, _)| j)
            else {
                return Ok(());
            };
            let (Some(prev), Some(gone)) = (models.get(j - 1), models.get(j)) else {
                return Ok(());
            };
            if let Some(o) = &prev.orig {
                let (tail, delta) = (gone.blk.tail, gone.blk.gdelta);
                // The global state is the sum of the pairs' deltas: what the dropped pair held
                // moves on.
                self.edit_pair(w, prev.pair, o, |nb| {
                    nb.tail = tail;
                    xor12(&mut nb.gdelta, &delta);
                })?;
            }
            for b in gone.pair {
                w.set(b, false);
            }
        }
    }

    // --- checks on names -------------------------------------------------------------------

    fn valid_name(&self, name: &str) -> Result<()> {
        let bad = |reason: &'static str| Error::InvalidName {
            reason: reason.into(),
        };
        if name.is_empty() {
            return Err(bad("empty"));
        }
        if name == "." || name == ".." {
            return Err(bad("reserved"));
        }
        if name.contains('/') || name.contains('\0') {
            return Err(bad("contains / or a null character"));
        }
        if name.len() > self.geo.name_max as usize {
            return Err(bad("too long for this volume"));
        }
        Ok(())
    }

    fn folder_pair(&self, node: NodeId) -> Result<[u32; 2]> {
        self.node(node)?
            .pair
            .ok_or(Error::NotADirectory { node: node.0 })
    }

    fn exists_in(&self, first: [u32; 2], name: &str) -> Result<bool> {
        Ok(self.find_item(first, name)?.is_some())
    }

    // --- data ------------------------------------------------------------------------------

    /// Reads `len` bytes into new blocks (or inline) and returns the struct that names them.
    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn store(
        &self,
        w: &mut WState,
        data: &mut dyn std::io::Read,
        len: u64,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<Struct> {
        if len > u64::from(self.geo.file_max) {
            return Err(no_space(
                len,
                u64::from(self.geo.file_max),
                "file too large",
            ));
        }
        let read_err = |e: std::io::Error| {
            Error::io(
                atlas_fs_core::error::IoContext::Path {
                    op: "reading",
                    path: std::path::PathBuf::from("the data to write"),
                },
                e,
            )
        };
        if len <= self.inline_max() as u64 {
            let mut buf = vec![0u8; usize::try_from(len).unwrap_or(0)];
            data.read_exact(&mut buf).map_err(read_err)?;
            if progress(len).is_break() {
                return Err(Error::Cancelled);
            }
            return Ok(Struct::Inline(buf));
        }
        let bs = self.bs();
        let n = ctz_blocks(len, self.geo.block_size);
        if n.saturating_add(4) > w.free {
            return Err(no_space(n, w.free, "volume full"));
        }
        let mut blocks: Vec<u32> = Vec::with_capacity(usize::try_from(n).unwrap_or(0));
        let mut done = 0u64;
        let mut failed = None;
        for idx in 0..n {
            let step = (|| -> Result<()> {
                let blk = self.alloc(w)?;
                blocks.push(blk);
                let ptrs = ctz_pointers(idx) as usize;
                let mut buf = vec![0xffu8; bs];
                for x in 0..ptrs {
                    let back = idx - (1u64 << x);
                    let target = blocks
                        .get(usize::try_from(back).unwrap_or(usize::MAX))
                        .copied()
                        .unwrap_or(NULL_BLOCK);
                    buf.get_mut(x * 4..x * 4 + 4)
                        .ok_or_else(|| Error::unsupported("a block too small for its pointers"))?
                        .copy_from_slice(&target.to_le_bytes());
                }
                let cap = ctz_capacity(idx + 1, self.geo.block_size)
                    - ctz_capacity(idx, self.geo.block_size);
                let take = usize::try_from(cap.min(len - done)).unwrap_or(0);
                let dst = buf
                    .get_mut(ptrs * 4..ptrs * 4 + take)
                    .ok_or_else(|| Error::unsupported("a block too small for its data"))?;
                data.read_exact(dst).map_err(read_err)?;
                self.write_block(blk, &buf)?;
                done += take as u64;
                if progress(done).is_break() {
                    return Err(Error::Cancelled);
                }
                Ok(())
            })();
            if let Err(e) = step {
                failed = Some(e);
                break;
            }
        }
        if let Some(e) = failed {
            for b in blocks {
                w.set(b, false);
            }
            return Err(e);
        }
        let head = blocks.last().copied().unwrap_or(NULL_BLOCK);
        Ok(Struct::Ctz {
            head,
            size: u32::try_from(len).unwrap_or(u32::MAX),
        })
    }

    fn rescan_if_stale(&self, w: &mut WState) -> Result<()> {
        if w.stale {
            let cursor = w.cursor;
            *w = self.scan()?.state;
            w.cursor = cursor;
        }
        Ok(())
    }

    // --- recovery --------------------------------------------------------------------------

    /// Finishes what a cut left: a half-done move, then the pairs no folder reaches.
    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    pub(crate) fn recover(&self) -> Result<()> {
        *lock(&self.pending_move) = None;
        lock(&self.cache).clear();
        let (_, g) = self.thread()?;
        let word = le32(&g, 0).unwrap_or(0);
        if (word >> 20) & 0x7ff == 0x4ff {
            let id = usize::try_from((word >> 10) & 0x3ff).unwrap_or(usize::MAX);
            let pair = [
                le32(&g, 4).unwrap_or(NULL_BLOCK),
                le32(&g, 8).unwrap_or(NULL_BLOCK),
            ];
            if pair_ok(pair, self.geo.block_count) {
                let cur = self.fetch(pair)?;
                let mut nb = (*cur).clone();
                if id < nb.entries.len() {
                    nb.entries.remove(id);
                }
                let mut mv = g;
                mv[3] &= 0x7f;
                xor12(&mut nb.gdelta, &mv);
                self.put(pair, &cur, nb)?;
            }
        }
        let (_, g) = self.thread()?;
        if le32(&g, 0).unwrap_or(0) & SYNC != 0 {
            let limit = self.geo.block_count;
            for _ in 0..limit {
                let tree = self.tree_pairs()?;
                let (list, _) = self.thread()?;
                let Some(at) = list.iter().position(|p| !tree.contains(&key(*p))) else {
                    break;
                };
                let (Some(pred), Some(orphan)) =
                    (at.checked_sub(1).and_then(|i| list.get(i)), list.get(at))
                else {
                    break;
                };
                let orphan_tail = self.fetch(*orphan)?.tail;
                let cur = self.fetch(*pred)?;
                let mut nb = (*cur).clone();
                nb.tail = orphan_tail.map(|t| Tail {
                    hard: cur.tail.is_some_and(|c| c.hard),
                    pair: t.pair,
                });
                self.put(*pred, &cur, nb)?;
            }
            let root = self.fetch(self.root)?;
            let mut nb = (*root).clone();
            set_sync(&mut nb.gdelta);
            self.put(self.root, &root, nb)?;
        }
        lock(&self.cache).clear();
        Ok(())
    }

    fn pred_in_thread(&self, pair: [u32; 2]) -> Result<[u32; 2]> {
        let (list, _) = self.thread()?;
        for p in &list {
            let b = self.fetch(*p)?;
            if b.tail.is_some_and(|t| key(t.pair) == key(pair)) {
                return Ok(*p);
            }
        }
        Err(corrupt(
            atlas_fs_core::error::Location::Unspecified,
            atlas_fs_core::error::CorruptKind::InvalidValue {
                field: "pair thread",
                value: u64::from(pair[0]),
            },
        ))
    }

    // --- the operations --------------------------------------------------------------------

    /// Adds `entry` to the folder at `parent`. With `thread`, the folder's last pair also takes
    /// the soft tail to that new folder pair (the list of pairs); when that is not the pair the
    /// entry goes to, the two writes are bridged by the sync bit.
    fn insert_entry(
        &self,
        w: &mut WState,
        parent: [u32; 2],
        entry: Entry,
        thread: Option<[u32; 2]>,
    ) -> Result<()> {
        let name = entry.name.clone().unwrap_or_default();
        let text = String::from_utf8_lossy(&name).into_owned();
        let arcs = self.chain_arcs(parent)?;
        if self.find_item(parent, &text)?.is_some() {
            return Err(Error::AlreadyExists { name: text });
        }
        let t = Self::target_index(&arcs, &name);
        let last = arcs.len().saturating_sub(1);
        let (Some((pair, cur)), Some((last_pair, last_cur))) = (arcs.get(t), arcs.get(last)) else {
            return Err(Error::NotFound { node: 0 });
        };
        let mut models = vec![Model {
            pair: *pair,
            blk: (**cur).clone(),
            orig: Some(Arc::clone(cur)),
        }];
        if let Some(m) = models.first_mut() {
            Self::insert_sorted(&mut m.blk, entry);
            if let Some(d) = thread {
                if t == last {
                    m.blk.tail = Some(Tail {
                        hard: false,
                        pair: d,
                    });
                } else {
                    self.edit_pair(w, *last_pair, last_cur, |nb| {
                        nb.tail = Some(Tail {
                            hard: false,
                            pair: d,
                        });
                        set_sync(&mut nb.gdelta);
                    })?;
                    set_sync(&mut m.blk.gdelta);
                }
            }
        }
        self.fit(w, &mut models)?;
        self.write_models(&models)
    }

    fn do_create_dir(&self, w: &mut WState, parent: NodeId, name: &str) -> Result<NodeId> {
        self.valid_name(name)?;
        let first = self.folder_pair(parent)?;
        if self.exists_in(first, name)? {
            return Err(Error::AlreadyExists { name: name.into() });
        }
        let old_tail = self.chain_arcs(first)?.last().and_then(|(_, b)| b.tail);
        let d = self.alloc_pair(w)?;
        let dir = Block {
            rev: 0,
            blk: 0,
            entries: Vec::new(),
            tail: old_tail.map(|t| Tail {
                hard: false,
                pair: t.pair,
            }),
            gdelta: [0; 12],
            end: 0,
        };
        self.put_new(d, dir)?;
        let entry = Entry {
            name: Some(name.as_bytes().to_vec()),
            ftype: F_DIR,
            st: Some(Struct::Dir(d)),
            attrs: Vec::new(),
        };
        self.insert_entry(w, first, entry, Some(d))?;
        self.intern_new(parent, name)
    }

    fn intern_new(&self, parent: NodeId, name: &str) -> Result<NodeId> {
        let first = self.folder_pair(parent)?;
        let item = self
            .find_item(first, name)?
            .ok_or(Error::NotFound { node: parent.0 })?;
        self.intern(parent.0, &item)
    }

    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn do_remove(&self, w: &mut WState, node: NodeId) -> Result<()> {
        let info = self.node(node)?;
        if node.0 == 0 {
            return Err(Error::unsupported("removing the root folder"));
        }
        let parent_first = self.folder_pair(NodeId(info.parent))?;
        let mut models = self.models(parent_first)?;
        let (pi, ei) =
            Self::find_in(&models, info.name.as_bytes()).ok_or(Error::NotFound { node: node.0 })?;
        let entry = models
            .get(pi)
            .and_then(|m| m.blk.entries.get(ei))
            .cloned()
            .ok_or(Error::NotFound { node: node.0 })?;
        if let Some(Struct::Dir(d)) = entry.st {
            // The folder must be empty, and leaves the list of pairs.
            let dchain = self.models(d)?;
            if dchain
                .iter()
                .any(|m| m.blk.entries.iter().any(|e| e.ftype != 0xff))
            {
                return Err(Error::NotEmpty);
            }
            let dtail = dchain.first().and_then(|m| m.blk.tail);
            let pred = self.pred_in_thread(d)?;
            if let Some(m) = models.get_mut(pi) {
                m.blk.entries.remove(ei);
            }
            let new_tail = dtail.map(|t| Tail {
                hard: false,
                pair: t.pair,
            });
            let mut dsum = [0u8; 12];
            for m in &dchain {
                xor12(&mut dsum, &m.blk.gdelta);
            }
            if let Some(pm) = models.iter_mut().find(|m| key(m.pair) == key(pred)) {
                // The predecessor is in this folder's chain: one set of writes.
                pm.blk.tail = new_tail;
                xor12(&mut pm.blk.gdelta, &dsum);
                self.fit(w, &mut models)?;
                self.write_models(&models)?;
            } else {
                if let Some(m) = models.get_mut(pi) {
                    set_sync(&mut m.blk.gdelta);
                }
                self.fit(w, &mut models)?;
                self.write_models(&models)?;
                let cur = self.fetch(pred)?;
                self.edit_pair(w, pred, &cur, |nb| {
                    nb.tail = new_tail;
                    xor12(&mut nb.gdelta, &dsum);
                    set_sync(&mut nb.gdelta);
                })?;
            }
            for chain_pair in dchain.iter().map(|m| m.pair) {
                for b in chain_pair {
                    w.set(b, false);
                }
            }
        } else {
            if let Some(m) = models.get_mut(pi) {
                m.blk.entries.remove(ei);
            }
            self.write_models(&models)?;
            self.free_struct(w, entry.st.as_ref());
        }
        self.compact(w, parent_first)?;
        self.forget_node(node);
        Ok(())
    }

    #[allow(clippy::arithmetic_side_effects)] // operands are in-memory lengths, counts below the block count, or indexes just bounds-checked
    fn do_rename(
        &self,
        w: &mut WState,
        node: NodeId,
        new_parent: NodeId,
        new_name: &str,
    ) -> Result<()> {
        self.valid_name(new_name)?;
        let info = self.node(node)?;
        if node.0 == 0 {
            return Err(Error::unsupported("renaming the root folder"));
        }
        if info.parent == new_parent.0 && info.name == new_name {
            return Ok(());
        }
        // A folder cannot go into itself.
        if info.kind == NodeKind::Directory {
            let mut at = new_parent.0;
            loop {
                if at == node.0 {
                    return Err(Error::unsupported("moving a folder into itself"));
                }
                if at == 0 {
                    break;
                }
                at = self.node(NodeId(at))?.parent;
            }
        }
        let src_first = self.folder_pair(NodeId(info.parent))?;
        let dst_first = self.folder_pair(new_parent)?;
        let mut src = self.models(src_first)?;
        let (pi, ei) =
            Self::find_in(&src, info.name.as_bytes()).ok_or(Error::NotFound { node: node.0 })?;
        let mut entry = src
            .get(pi)
            .and_then(|m| m.blk.entries.get(ei))
            .cloned()
            .ok_or(Error::NotFound { node: node.0 })?;
        entry.name = Some(new_name.as_bytes().to_vec());
        let same_folder = key(src_first) == key(dst_first);
        let target_exists = if same_folder {
            Self::find_in(&src, new_name.as_bytes()).is_some()
        } else {
            self.exists_in(dst_first, new_name)?
        };
        if target_exists {
            return Err(Error::AlreadyExists {
                name: new_name.into(),
            });
        }
        let dst_arcs = self.chain_arcs(dst_first)?;
        let t = Self::target_index(&dst_arcs, new_name.as_bytes());
        if same_folder && pi == t {
            // Both changes are in one pair: one commit.
            if let Some(m) = src.get_mut(pi) {
                m.blk.entries.remove(ei);
                Self::insert_sorted(&mut m.blk, entry);
            }
            self.fit(w, &mut src)?;
            self.write_models(&src)?;
        } else {
            // The new name first, with the move recorded in the global state; then the old name goes.
            let src_pair = src
                .get(pi)
                .map(|m| m.pair)
                .ok_or(Error::NotFound { node: node.0 })?;
            let id = u16::try_from(ei).map_err(|_| Error::NotFound { node: node.0 })?;
            let delta = move_delta(id, src_pair);
            let Some((dpair, dcur)) = dst_arcs.get(t) else {
                return Err(Error::NotFound { node: node.0 });
            };
            let mut dst = vec![Model {
                pair: *dpair,
                blk: (**dcur).clone(),
                orig: Some(Arc::clone(dcur)),
            }];
            if let Some(m) = dst.first_mut() {
                Self::insert_sorted(&mut m.blk, entry);
                xor12(&mut m.blk.gdelta, &delta);
            }
            self.fit(w, &mut dst)?;
            self.write_models(&dst)?;
            let cur = self.fetch(src_pair)?;
            let mut nb = (*cur).clone();
            if ei < nb.entries.len() {
                nb.entries.remove(ei);
            }
            xor12(&mut nb.gdelta, &delta);
            self.put(src_pair, &cur, nb)?;
            self.compact(w, src_first)?;
        }
        self.rename_node(node, new_parent.0, new_name);
        Ok(())
    }

    /// Replaces one entry's data and gives back the old.
    fn do_replace(
        &self,
        w: &mut WState,
        node: NodeId,
        edit: &mut dyn FnMut(&mut Entry) -> Result<()>,
    ) -> Result<Option<Struct>> {
        let info = self.node(node)?;
        if node.0 == 0 {
            return Err(Error::unsupported("changing the root folder"));
        }
        let first = self.folder_pair(NodeId(info.parent))?;
        let mut models = self.models(first)?;
        let (pi, ei) =
            Self::find_in(&models, info.name.as_bytes()).ok_or(Error::NotFound { node: node.0 })?;
        let e = models
            .get_mut(pi)
            .and_then(|m| m.blk.entries.get_mut(ei))
            .ok_or(Error::NotFound { node: node.0 })?;
        let old = e.st.clone();
        edit(e)?;
        self.fit(w, &mut models)?;
        self.write_models(&models)?;
        Ok(old)
    }

    fn lfs_attr(name: &str) -> Result<u8> {
        name.strip_prefix("littlefs.0x")
            .and_then(|h| u8::from_str_radix(h, 16).ok())
            .ok_or_else(|| Error::unsupported("attributes other than littlefs.0x<type>"))
    }
}

impl LittleFs {
    /// The blocks no pair and no file reaches (writable mounts; 0 otherwise).
    pub fn free_blocks(&self) -> u64 {
        self.inner.write.as_ref().map_or(0, |w| lock(&w.state).free)
    }

    fn with_writer<T>(&self, f: impl FnOnce(&Inner, &mut WState) -> Result<T>) -> Result<T> {
        let inner = &*self.inner;
        let writer = inner.writer()?;
        let mut guard = lock(&writer.state);
        inner.rescan_if_stale(&mut guard)?;
        let result = f(inner, &mut guard);
        if result.is_err() {
            guard.stale = true;
        }
        result
    }
}

/// Mounts a littlefs volume for writing. A move or a list of pairs a power cut left half done is
/// finished first.
pub fn mount_writable(target: Arc<dyn BlockTarget>) -> Result<LittleFs> {
    mount_writable_with(target, MountOptions::default())
}

/// [`mount_writable`] with `options`.
pub fn mount_writable_with(
    target: Arc<dyn BlockTarget>,
    options: MountOptions,
) -> Result<LittleFs> {
    let writer = Writer {
        target: Arc::clone(&target),
        state: Mutex::new(WState {
            used: Vec::new(),
            free: 0,
            cursor: 2,
            stale: true,
        }),
    };
    let fs = build(target, options, Some(writer))?;
    if fs.inner.geo.block_count > MAX_WRITE_BLOCKS {
        return Err(Error::unsupported(
            "writing a volume of more than 64 million blocks",
        ));
    }
    fs.inner.recover()?;
    let scan = fs.inner.scan()?;
    *lock(&fs.inner.writer()?.state) = scan.state;
    Ok(fs)
}

impl FileSystemWrite for LittleFs {
    fn write_support(&self, _node: NodeId) -> WriteSupport {
        let mut s = WriteSupport::all();
        s.streams = atlas_fs_core::fs::Allowed::Yes;
        s
    }

    fn create_dir(&self, parent: NodeId, name: &str, _times: &NewTimes) -> Result<NodeId> {
        self.with_writer(|i, w| i.do_create_dir(w, parent, name))
    }

    fn create_file(
        &self,
        parent: NodeId,
        name: &str,
        data: &mut dyn std::io::Read,
        len: u64,
        _times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<NodeId> {
        self.with_writer(|i, w| {
            i.valid_name(name)?;
            let first = i.folder_pair(parent)?;
            if i.exists_in(first, name)? {
                return Err(Error::AlreadyExists { name: name.into() });
            }
            let st = i.store(w, data, len, progress)?;
            let entry = Entry {
                name: Some(name.as_bytes().to_vec()),
                ftype: F_REG,
                st: Some(st.clone()),
                attrs: Vec::new(),
            };
            if let Err(e) = i.insert_entry(w, first, entry, None) {
                i.free_struct(w, Some(&st));
                return Err(e);
            }
            i.intern_new(parent, name)
        })
    }

    fn overwrite(
        &self,
        node: NodeId,
        data: &mut dyn std::io::Read,
        len: u64,
        _times: &NewTimes,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        self.with_writer(|i, w| {
            let info = i.node(node)?;
            if info.kind == NodeKind::Directory {
                return Err(Error::IsADirectory { node: node.0 });
            }
            let st = i.store(w, data, len, progress)?;
            let new = st.clone();
            match i.do_replace(w, node, &mut |e| {
                e.st = Some(new.clone());
                Ok(())
            }) {
                Ok(old) => {
                    i.free_struct(w, old.as_ref());
                    Ok(())
                }
                Err(e) => {
                    i.free_struct(w, Some(&st));
                    Err(e)
                }
            }
        })
    }

    fn rename(&self, node: NodeId, new_parent: NodeId, new_name: &str) -> Result<()> {
        self.with_writer(|i, w| i.do_rename(w, node, new_parent, new_name))
    }

    fn remove(&self, node: NodeId) -> Result<()> {
        self.with_writer(|i, w| i.do_remove(w, node))
    }

    fn check_name(&self, parent: NodeId, name: &str) -> Result<()> {
        self.inner.valid_name(name)?;
        let first = self.inner.folder_pair(parent)?;
        if self.inner.exists_in(first, name)? {
            return Err(Error::AlreadyExists { name: name.into() });
        }
        Ok(())
    }

    fn write_xattr(
        &self,
        node: NodeId,
        name: &str,
        data: &mut dyn std::io::Read,
        len: u64,
        progress: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Result<()> {
        let kind = Inner::lfs_attr(name)?;
        if len > u64::from(self.inner.geo.attr_max.min(crate::format::MAX_ATTR_LEN)) {
            return Err(Error::unsupported(
                "an attribute longer than this volume allows",
            ));
        }
        let mut value = vec![0u8; usize::try_from(len).unwrap_or(0)];
        data.read_exact(&mut value).map_err(|e| {
            Error::io(
                atlas_fs_core::error::IoContext::Path {
                    op: "reading",
                    path: std::path::PathBuf::from("the attribute"),
                },
                e,
            )
        })?;
        if progress(len).is_break() {
            return Err(Error::Cancelled);
        }
        self.with_writer(|i, w| {
            i.do_replace(w, node, &mut |e| {
                e.attrs.retain(|(k, _)| *k != kind);
                e.attrs.push((kind, value.clone()));
                e.attrs.sort_by_key(|(k, _)| *k);
                Ok(())
            })
            .map(|_| ())
        })
    }

    fn remove_xattr(&self, node: NodeId, name: &str) -> Result<()> {
        let kind = Inner::lfs_attr(name)?;
        self.with_writer(|i, w| {
            i.do_replace(w, node, &mut |e| {
                e.attrs.retain(|(k, _)| *k != kind);
                Ok(())
            })
            .map(|_| ())
        })
    }

    fn check(&self) -> Result<CheckReport> {
        let writer = self.inner.writer()?;
        let guard = lock(&writer.state);
        let _ = &guard;
        let scan = self.inner.scan()?;
        let mut report = CheckReport {
            problems: Vec::new(),
            checked: scan.checked,
        };
        for (kind, message) in scan.problems {
            report.add(kind, message);
        }
        Ok(report)
    }

    fn close(&self) -> Result<()> {
        self.inner.writer()?.target.flush()
    }
}
