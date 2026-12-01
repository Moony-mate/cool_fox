//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one).
const BLOCK: u64 = 64 << 20;

/// The size of a block of textures: `VICTORY_TEXTURE_BLOCK_MB` or
/// `VICTORY_POOL_BLOCK_MB` (4 to 64, a power of two; 64 unless set). A block
/// goes back to the card only when no texture is left in it; while the title
/// streams textures in and out, a third of 64 MiB blocks stood free in pieces
/// (0.95 of 3.07 GB) on a card over its budget, and smaller ones empty out more
/// often.
fn texture_block() -> u64 {
    static SIZE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        ["VICTORY_TEXTURE_BLOCK_MB", "VICTORY_POOL_BLOCK_MB"]
            .into_iter()
            .find_map(|name| {
                std::env::var(name)
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .filter(|mb| (4..=64).contains(mb) && mb.is_power_of_two())
            })
            .map_or(BLOCK, |mb| mb << 20)
    })
}

/// Optional maximum allocation size eligible for the texture block pool
/// (`VICTORY_POOL_MAX_KB`, in KiB). Larger textures get committed resources
/// so a single large mip chain cannot pin a 4-64 MiB block after neighbors free.
fn texture_pool_max_bytes() -> Option<u64> {
    static MAX: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        std::env::var("VICTORY_POOL_MAX_KB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&kb| kb > 0)
            .map(|kb| kb << 10)
    })
}
/// Blocks with nothing in them that are kept. This and the other counts of
/// kept blocks ([`SPARE_KEPT`], [`kept_for`], [`ahead`], [`SPARES`]) are of
/// 64 MiB ([`BLOCK`]); a pool of smaller blocks keeps as many bytes in more of
/// them ([`Pool::scale`]): `VICTORY_TEXTURE_BLOCK_MB` changes the size of a
/// block and nothing else.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 8;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let critical = crate::residency::critical_pressure() || crate::residency::critical_commit();
    let keep = crate::host::keep_freed();
    let limit = texture_spares_for(memory, keep, pressure, critical);
    SPARES.store(limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    if let Ok(mut pool) = TEXTURES.try_lock() {
        let freed = pool.reclaim(tick, limit, true);
        drop(pool);
        drop(freed);
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = staging_spares_for(limit, crate::residency::limited_host_ram(), pressure, critical);
        let freed = pool.reclaim(tick, staging_limit, true);
        drop(pool);
        drop(freed);
    }
}

fn texture_spares_for(memory: Option<[u64; 4]>, keep: bool, pressure: bool, critical: bool) -> usize {
    if critical {
        return 0;
    }
    if pressure {
        return 1;
    }
    if let Some([budget, used, ..]) = memory
        && budget <= (10 << 30)
        && used > (2600 << 20)
    {
        return 1;
    }
    spares(memory, keep)
}

fn configured_staging_spares() -> usize {
    static ASKED: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *ASKED.get_or_init(|| {
        std::env::var("VICTORY_STAGING_SPARES")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(STAGING_KEPT, |v| v.min(STAGING_KEPT))
    })
}

fn staging_spares_for(limit: usize, limited_ram: bool, pressure: bool, critical: bool) -> usize {
    let cap = configured_staging_spares();
    if critical || pressure {
        0
    } else if limited_ram {
        limit.min(1).min(cap)
    } else {
        STAGING_KEPT.min(limit).min(cap)
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => kept_for(budget),
        _ => SPARE,
    }
}

/// Empty blocks kept while the card has room: [`SPARE_KEPT`], or below a
/// 12 GiB budget a tenth of it (an 8 GB card's 5.4 GB: 8 blocks, where 64
/// were 4 GiB of empty blocks on it).
fn kept_for(budget: u64) -> usize {
    if budget >= 12 << 30 {
        return SPARE_KEPT;
    }
    ((budget / 10 / BLOCK) as usize).clamp(SPARE, SPARE_KEPT)
}

/// What a piece given back waits for besides [`REST`]: every submission
/// begun or queued when it came back has finished, [`crate::host::bury_lag`]
/// more after them, and [`SETTLE`] ms. Then
/// nothing the card was told before is still running (as [`REST`] is meant
/// to make sure of) and the piece is used again. With [`REST`] alone, the
/// pieces of the textures and staging buffers of a world loading at some
/// 1 GB/s rested 2.5 s each: 4.1 GB of texture blocks and 2.8 GB of staging
/// on an 8 GB card that also shows a desktop (run vtree4, under Proton, where
/// what does not fit is refused and not moved to the PC's memory).
/// `VICTORY_POOL_FENCED=0`: [`REST`] alone, as before.
#[derive(Clone, Copy)]
struct Resting {
    at: u64,
    begun: u64,
}

/// Milliseconds a piece given back rests at least ([`Resting`]).
const SETTLE: u64 = 100;

impl Resting {
    fn now(at: u64) -> Resting {
        Resting { at, begun: crate::host::submissions().0 + crate::queue::queued() }
    }

    fn over(self, now: u64, finished: u64) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_FENCED").is_none_or(|v| v != "0"))
            // (Before any submission there is nothing to wait for, and
            // nothing to tell the timer from: it decides.)
            && self.begun > 0
            && now >= self.at + SETTLE
            // With the same margin as objects let go ([`crate::host::retire`]).
            && finished.saturating_sub(crate::host::bury_lag()) >= self.begun
    }
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }

    /// Its bytes.
    fn bytes(&self) -> u64 {
        self.0.values().sum()
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    size: u64,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
    /// Being emptied ([`Pool::drain`]): nothing new is cut from it, and it
    /// goes back to the card as soon as it is empty.
    drain: bool,
    /// When it began to be emptied (ms), and until when it is not chosen
    /// again after it did not empty in time.
    drain_at: u64,
    drain_not_before: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back: when each may be used again at the latest, the
    /// submissions begun (and queued) when it came back ([`Resting`]), and
    /// the piece.
    resting: VecDeque<(u64, Resting, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    retry_growth_at: u64,
    /// The size of its blocks: 0, [`BLOCK`].
    block: u64,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize) -> Pool<B> {
        Pool { blocks: Vec::new(), resting: VecDeque::new(), spare: 0, most, retry_growth_at: 0, block: 0 }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    fn size(&self) -> u64 {
        if self.block == 0 { BLOCK } else { self.block }
    }

    /// Its blocks to one of [`BLOCK`]: the counts of kept blocks are of those.
    fn scale(&self) -> usize {
        (BLOCK / self.size()).max(1) as usize
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    fn take_sized(&mut self, len: u64, align: u64, now: u64, mut make: impl FnMut() -> Option<(B, u64)>) -> Option<(Piece, B, bool)> {
        self.take_ripe_sized(len, align, now, Ripe::ALL, &mut make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        let size = self.size();
        self.take_ripe_sized(len, align, now, ripe, || make().map(|b| (b, size)))
    }

    fn take_ripe_sized(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<(B, u64)>,
    ) -> Option<(Piece, B, bool)> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        let size = self.size();
        if len == 0 || len > if ripe.ahead > 0 { size } else { size / 2 } {
            return None;
        }
        self.rested(now);
        // Blocks in use first, the empty ones after: one cut from an empty
        // block kept ahead has another made ahead in its place, and those
        // grew the blocks by a gigabyte while the card had no room
        // (`fits_free`).
        let mut found = None;
        'look: for empty in [false, true] {
            for (i, block) in self.blocks.iter_mut().enumerate() {
                if let Some(block) = block
                    && !block.drain
                    && ripe.is(block)
                    && block.free.whole(block.size) == empty
                    && let Some(start) = block.free.take(len, align)
                {
                    found = Some((i, start));
                    break 'look;
                }
            }
        }
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| Some((b.as_ref().filter(|b| !b.drain)?.made, i)))
                .collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        // A failed 64 MiB block must not trigger another driver call for each
        // small texture. Existing free ranges remain usable during backoff.
        let only_free = only_free();
        let (i, start) = match found {
            Some(found) => found,
            None if only_free => return None,
            None => {
                // Under host commit pressure, drop spare empty blocks in this
                // pool before asking the driver for a fresh upload block.
                if crate::residency::limited_host_ram() || crate::residency::pressured() {
                    let _ = self.reclaim(now, 0, true);
                }
                let (memory, block_size) = self.grow(now, &mut make)?;
                let i = self.add_sized(memory, block_size, ripe.started);
                (i, self.blocks[i].as_mut()?.free.take(len, align)?)
            }
        };
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            let empty = self.blocks.iter().flatten().filter(|b| b.free.whole(b.size)).count();
            if !only_free
                && empty < ripe.ahead * self.scale()
                && let Some((memory, block_size)) = self.grow(now, &mut make)
            {
                self.add_sized(memory, block_size, ripe.started);
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<(B, u64)>) -> Option<(B, u64)> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn add(&mut self, memory: B, made: u64) -> usize {
        self.add_sized(memory, self.size(), made)
    }

    fn add_sized(&mut self, memory: B, size: u64, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block {
            memory,
            size,
            free: Ranges::new(size),
            used_to: 0,
            made,
            since: crate::host::now_ms(),
            drain: false,
            drain_at: 0,
            drain_not_before: 0,
        });
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, Resting::now(now), piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        let _ = self.reclaim(now, SPARES.load(Ordering::Relaxed), false);
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) -> Vec<B> {
        let mut any = false;
        let mut freed = Vec::new();
        let finished = crate::host::submissions().1;
        while let Some(&(ready, resting, piece)) = self.resting.front()
            && (ready <= now || resting.over(now, finished))
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                any |= block.free.whole(block.size);
            }
        }
        // A block that was being emptied and is empty goes at once.
        for block in &mut self.blocks {
            if block.as_ref().is_some_and(|b| b.drain && b.free.whole(b.size)) {
                *block = None;
                DRAINED[0].fetch_add(1, Ordering::Relaxed);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most) * self.scale();
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            for slot in &mut self.blocks {
                if slot.as_ref().is_some_and(|b| b.free.whole(b.size)) {
                    spare += 1;
                    if spare > most
                        && let Some(gone) = slot.take()
                    {
                        freed.push(gone.memory);
                    }
                }
            }
        }
        freed
    }

    fn total_bytes(&self) -> u64 {
        self.blocks.iter().flatten().map(|b| b.size).sum()
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    /// Picks blocks to empty, the ones with the least in them first, and
    /// says which are being emptied (their places): nothing new is cut from
    /// them ([`Block::drain`]), who calls makes the textures in them again
    /// elsewhere, and each goes back to the card when its last piece has come
    /// back ([`Pool::reclaim`]).
    ///
    /// - What is being emptied takes nothing meanwhile, so its whole size is
    ///   off the pool: at most `most` bytes of blocks at a time, and only
    ///   while twice what is in them is free in the blocks that stay.
    /// - Nothing new while less than `least` bytes are free in the blocks in
    ///   use: there is little to gain.
    /// - The blocks of `pinned` hold something that does not move: never
    ///   chosen, and no longer emptied if they were.
    /// - One that is not empty [`DRAIN_GIVE_UP_MS`] after it began takes
    ///   textures again and is left alone for [`DRAIN_LEFT_ALONE_MS`].
    fn drain(&mut self, now: u64, most: u64, least: u64, pinned: &std::collections::HashSet<usize>) -> Vec<usize> {
        let size = self.size();
        for (i, block) in self.blocks.iter_mut().enumerate() {
            let Some(block) = block else { continue };
            if block.drain && pinned.contains(&i) {
                block.drain = false;
            }
            if block.drain && now.saturating_sub(block.drain_at) > DRAIN_GIVE_UP_MS {
                block.drain = false;
                block.drain_not_before = now + DRAIN_LEFT_ALONE_MS;
                DRAINED[1].fetch_add(1, Ordering::Relaxed);
            }
        }
        // (place, bytes in it, being emptied, may be chosen) of the blocks in use.
        let mut used: Vec<(usize, u64, bool, bool)> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(i, b)| {
                b.as_ref()
                    .filter(|b| !b.free.whole(size))
                    .map(|b| (i, size - b.free.bytes(), b.drain, now >= b.drain_not_before && !pinned.contains(&i)))
            })
            .collect();
        let free: u64 = used.iter().map(|b| size - b.1).sum();
        let mut out: Vec<usize> = used.iter().filter(|b| b.2).map(|b| b.0).collect();
        if free < least {
            return out;
        }
        let mut taken = out.len() as u64 * size;
        let mut moving: u64 = used.iter().filter(|b| b.2).map(|b| b.1).sum();
        let mut room: u64 = used.iter().filter(|b| !b.2).map(|b| size - b.1).sum::<u64>() / 2;
        // The emptiest first; of two alike the one made last (the highest place).
        used.sort_unstable_by_key(|b| (b.1, std::cmp::Reverse(b.0)));
        for &(i, bytes, drain, may) in &used {
            if drain || !may {
                continue;
            }
            // Its own free bytes are no room for what leaves it.
            let left = room.saturating_sub((size - bytes) / 2);
            if taken + size > most || moving + bytes > left {
                break;
            }
            taken += size;
            moving += bytes;
            room = left;
            if let Some(block) = self.blocks[i].as_mut() {
                block.drain = true;
                block.drain_at = now;
                out.push(i);
            }
        }
        out
    }
}

/// See [`Pool::drain`].
const DRAIN_GIVE_UP_MS: u64 = 15_000;
const DRAIN_LEFT_ALONE_MS: u64 = 120_000;

/// Texture blocks emptied and given back to the card ([`drain_blocks`]), and
/// blocks it gave up emptying, since the start.
pub(crate) static DRAINED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::new(STAGING_KEPT));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    { let pool = lock(&TEXTURES); pool.blocks() as u64 * pool.size() }.saturating_sub(HELD.load(Ordering::Relaxed))
}

thread_local! {
    /// While set ([`only_free_pieces`]), textures on this thread are cut only
    /// from the free ranges of blocks there are: no block is made, and a
    /// texture that finds none is not made at all (`resource.rs` makes no
    /// texture of its own in its place).
    static ONLY_FREE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Textures made on this thread until the guard is dropped take no more of the
/// card: see [`ONLY_FREE`]. For the texture pass's free-pieces path, on a card
/// over its budget.
pub(crate) fn only_free_pieces() -> OnlyFree {
    OnlyFree(ONLY_FREE.with(|f| f.replace(true)))
}

/// Whether [`only_free_pieces`] holds on this thread.
pub(crate) fn only_free() -> bool {
    ONLY_FREE.with(std::cell::Cell::get)
}

/// See [`only_free_pieces`]; what was set before.
pub(crate) struct OnlyFree(bool);

impl Drop for OnlyFree {
    fn drop(&mut self) {
        ONLY_FREE.with(|f| f.set(self.0));
    }
}

/// Whether a texture of `len` bytes (at 64 KiB) fits in a free range of a
/// block in use now (not one of the empty ones kept ahead): made there, it takes none of the card's memory that
/// is not ours already.
pub(crate) fn fits_free(len: u64) -> bool {
    const ALIGN: u64 = 64 << 10;
    let mut pool = lock(&TEXTURES);
    pool.rested(now());
    let size = pool.size();
    pool.blocks.iter().flatten().filter(|b| !b.drain && !b.free.whole(size)).any(|b| {
        b.free.0.iter().any(|(&start, &size)| start.next_multiple_of(ALIGN) + len <= start + size)
    })
}

/// [`Pool::drain`] of the texture blocks.
///
/// A block goes back to the card only when it is empty, and the textures a
/// world keeps lie thinly over all of them once the ones it loaded with were
/// let go: 1.0 to 1.4 GB of 2.7 to 3.3 GB of blocks stood free inside them on
/// an 8 GB card that was full (runs pd2, pd3).
pub(crate) fn drain_blocks(most: u64, least: u64, pinned: &std::collections::HashSet<usize>) -> Vec<usize> {
    let mut pool = lock(&TEXTURES);
    let now = now();
    pool.rested(now);
    pool.drain(now, most, least, pinned)
}

/// No texture block is being emptied any more: they take textures again.
pub(crate) fn drain_stop() {
    for block in lock(&TEXTURES).blocks.iter_mut().flatten() {
        block.drain = false;
    }
}

/// The place in the pool of the block `texture` lies in; `None`: in none.
pub(crate) fn block_of(texture: &ID3D12Resource) -> Option<usize> {
    let mut size = size_of::<*mut c_void>() as u32;
    let mut object: *mut c_void = std::ptr::null_mut();
    // SAFETY: an interface pointer is read (with a reference of its own,
    // given back below); the object is a `Reclaim` of ours, alive while the
    // texture is.
    unsafe {
        texture.GetPrivateData(&KEY, &mut size, Some((&raw mut object).cast())).ok()?;
        if object.is_null() {
            return None;
        }
        let block = (*object.cast::<Reclaim>()).piece.block;
        release(object);
        Some(block)
    }
}

/// Bytes of the card's memory in texture blocks.
pub(crate) fn texture_block_bytes() -> u64 {
    let pool = lock(&TEXTURES);
    pool.blocks() as u64 * pool.size()
}

pub(crate) fn block_mib() -> [u64; 3] {
    let tex_total = lock(&TEXTURES).total_bytes();
    let tex_free = tex_total.saturating_sub(HELD.load(Ordering::Relaxed));
    let stage_total = lock(&STAGING).total_bytes();
    [tex_total >> 20, tex_free >> 20, stage_total >> 20]
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 2] {
    let [tex, _, stage] = block_mib();
    [tex, stage]
}

/// Drops idle empty upload staging blocks (non-blocking if `STAGING` is held).
pub(crate) fn trim_staging() {
    let freed = {
        let Ok(mut pool) = STAGING.try_lock() else {
            return;
        };
        pool.reclaim(now(), 0, true)
    };
    drop(freed);
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let min_block = bytes.max(8 << 20);
    let (piece, memory, again) = lock(&STAGING).take_sized(bytes, 512, now(), || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return None;
        }
        let (buffer, data, granted) = host.upload_buffer_stepped(BLOCK, min_block)?;
        crate::host::name(&buffer, || "staging of textures (a block)".into());
        Some((Upload(buffer, data), granted))
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            lock(&TEXTURES).give(gone.piece, now());
        }
        left
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    while recent.front().is_some_and(|r| r.1 + 1000 < now) {
        recent.pop_front();
    }
    recent.push_back((texture.as_raw() as usize, now));
}

/// The private data a texture in a block carries: what gives its piece back.
const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

/// Whether `texture` lies in a block (made by [`texture`]), so it may lie
/// where another texture did. One of its own (larger than the pool takes,
/// or refused by it) is a committed resource, and an aliasing barrier on
/// one of those is invalid: the list does not close (`E_INVALIDARG` at
/// start with 16 MiB blocks, where textures over 8 MiB are their own).
pub(crate) fn in_block(texture: &ID3D12Resource) -> bool {
    let mut size = 0u32;
    // SAFETY: a size query (no data written) of a live resource.
    unsafe { texture.GetPrivateData(&KEY, &mut size, None) }.is_ok()
}

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece) {
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most): 64 KiB each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = if small_alignment_might_fit(&d) {
        u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT)
    } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if d.Alignment != 0 && (info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment) {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    if texture_pool_max_bytes().is_some_and(|max_bytes| info.SizeInBytes > max_bytes) {
        return None;
    }
    let mut pool = lock(&TEXTURES);
    if pool.block == 0 {
        pool.block = texture_block();
    }
    let block = pool.block;
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = pool.take_ripe(info.SizeInBytes, info.Alignment.max(1), now(), Ripe::now(), || {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: block,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, "no block of texture memory");
        }
        if let Some(h) = &heap
            && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
        {
            tracing::warn!(error = %e, "a block of texture memory is not resident");
            return None;
        }
        heap
    })?;
    drop(pool);
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                crate::book::block(&heap, &made, piece.start, block);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(&TEXTURES).give(piece, now());
            None
        }
    }
}

/// Rule out only descriptions that cannot use 4 KiB alignment. For the
/// remaining cases the driver still decides, including its tile rounding.
fn small_alignment_might_fit(d: &D3D12_RESOURCE_DESC) -> bool {
    if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER
        || d.SampleDesc.Count != 1
        || d.Layout != D3D12_TEXTURE_LAYOUT_UNKNOWN
        || d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)
        || d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL)
    { return false; }
    let Some((bytes, block)) = crate::resource::element(d.Format.0 as u32) else { return true; };
    // One slice is a lower bound even for arrays and volumes. Do not
    // reject a small slice just because the complete array is large.
    d.Width.div_ceil(block).checked_mul(u64::from(d.Height).div_ceil(block))
        .and_then(|blocks| blocks.checked_mul(bytes))
        .is_some_and(|minimum| minimum <= D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_alignment_does_not_rule_out_large_arrays_of_small_slices() {
        let mut d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: 64, Height: 64,
            DepthOrArraySize: 128, MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(28),
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        assert!(small_alignment_might_fit(&d), "the driver must still check array layout rounding");
        d.Format = windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(0);
        assert!(small_alignment_might_fit(&d), "unknown formats retain their old driver query");
        d.Format = windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(28);
        d.Width = u64::MAX;
        assert!(!small_alignment_might_fit(&d));
        d.Width = 64;
        d.SampleDesc.Count = 4;
        assert!(!small_alignment_might_fit(&d), "4 KiB alignment is never an MSAA alignment");
    }

    #[test]
    fn small_alignment_keeps_the_drivers_footprints_and_reduces_queries() {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
        let Some(host) = crate::host::host() else { return };
        let descriptions: Vec<_> = [(1024,512,99), (1024,512,71), (1920,1080,28),
                                    (512,512,10), (128,128,28), (160,90,42), (1024,1,42)]
            .into_iter().map(|(width,height,format)| D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D, Width: width, Height: height,
                DepthOrArraySize: 1, MipLevels: 1, Format: DXGI_FORMAT(format),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            }).collect();
        let query = |original: &D3D12_RESOURCE_DESC, legacy: bool| {
            let mut d = *original;
            d.Alignment = if legacy || small_alignment_might_fit(&d) { 4096 } else { 0 };
            // SAFETY: valid descriptions; this queries sizes without allocating the textures.
            let mut info = unsafe { host.device.GetResourceAllocationInfo(0, &[d]) };
            let mut calls = 1;
            if d.Alignment != 0 && (info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment) {
                d.Alignment = 0;
                info = unsafe { host.device.GetResourceAllocationInfo(0, &[d]) };
                calls += 1;
            }
            assert_ne!(info.SizeInBytes, u64::MAX);
            (info.SizeInBytes, info.Alignment, calls)
        };
        let mut saved = 0;
        for d in &descriptions {
            let before = query(d, true); let after = query(d, false);
            assert_eq!((before.0,before.1), (after.0,after.1));
            saved += before.2 - after.2;
        }
        assert!(saved >= 4, "the large captured formats should avoid their failed probes");
        let mut timing = Vec::new();
        for legacy in [true,false,true] {
            let started = std::time::Instant::now(); let mut calls = 0;
            for _ in 0..300 { for d in &descriptions { calls += query(d,legacy).2; } }
            timing.push((legacy,calls,started.elapsed().as_micros()));
        }
        eprintln!("allocation queries (legacy, calls, microseconds), same 2100 descriptions each: {timing:?}");
    }

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    /// The emptiest block is chosen (the one made last of two alike), never a
    /// pinned one, and only while there is room for what leaves it; nothing
    /// is cut from one being emptied; it goes when its last piece is back,
    /// and one that does not empty in time takes pieces again.
    #[test]
    fn the_emptiest_blocks_are_emptied_and_given_back() {
        /// Four blocks: block 0 full, blocks 1 to 3 a quarter each. The
        /// pieces kept, by block.
        fn pool() -> (Pool<u32>, Vec<Vec<Piece>>) {
            let mut pool: Pool<u32> = Pool::new(1);
            let quarter = pool.size() / 4;
            let mut made = 0;
            let mut pieces: Vec<Vec<Piece>> = (0..4).map(|_| Vec::new()).collect();
            for _ in 0..16 {
                let piece = pool
                    .take(quarter, 1, 0, || {
                        made += 1;
                        Some(made)
                    })
                    .unwrap()
                    .0;
                pieces[piece.block].push(piece);
            }
            assert_eq!(pool.blocks(), 4);
            for block in 1..4 {
                for extra in pieces[block].split_off(1) {
                    // Given back and rested at once.
                    pool.blocks[extra.block].as_mut().unwrap().free.give(extra.start, extra.len);
                }
            }
            (pool, pieces)
        }
        let none = std::collections::HashSet::new();
        let (mut p, mut pieces) = pool();
        let size = p.size();
        // Less free than `least`: nothing.
        assert!(p.drain(1000, size, 16 * size, &none).is_empty());
        // The emptiest, and of those alike the one made last.
        assert_eq!(p.drain(1000, size, 0, &none), [3]);
        // No second one, whatever `most`: a quarter block more would leave
        // less free in the others than twice what is being moved.
        assert_eq!(p.drain(1000, 4 * size, 0, &none), [3]);
        // Nothing is cut from it: a new piece goes to block 1.
        let (piece, ..) = p.take(size / 4, 1, 1000, || None).unwrap();
        assert_eq!(piece.block, 1);
        // Its last piece comes back: the block goes.
        p.give(pieces[3].pop().unwrap(), 1000);
        p.reclaim(1000 + REST + 1, 8, true);
        assert!(p.blocks[3].is_none());

        // A pinned block is not chosen.
        let (mut p, _) = pool();
        assert_eq!(p.drain(1000, size, 0, &std::collections::HashSet::from([3])), [2]);
        // It does not empty in time: it takes pieces again, and is left alone
        // for a while (block 3 is chosen in its place, no longer pinned).
        let late = 1000 + DRAIN_GIVE_UP_MS + 1;
        assert_eq!(p.drain(late, size, 0, &none), [3]);
        assert!(!p.blocks[2].as_ref().unwrap().drain);
        // A block being emptied that turns out pinned is let be at once.
        assert_eq!(p.drain(late + 1, size, 0, &std::collections::HashSet::from([3])), [1]);
        assert!(!p.blocks[3].as_ref().unwrap().drain);
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        const GB: u64 = 1 << 30;
        assert_eq!(spares(Some([100 * GB, 84 * GB, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100 * GB, 85 * GB, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100 * GB, 10 * GB, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
        // A small card keeps a tenth of its budget empty, not 4 GiB.
        assert_eq!(spares(Some([5 * GB + GB / 2, GB, 0, 0]), true), 8);
        assert_eq!(spares(Some([GB, 0, 0, 0]), true), SPARE);

        assert_eq!(texture_spares_for(Some([8 * GB, 2700 << 20, 0, 0]), true, false, false), 1);
        assert_eq!(texture_spares_for(Some([8 * GB, 2700 << 20, 0, 0]), true, true, true), 0);
        assert_eq!(staging_spares_for(8, true, false, false), 1);
        assert_eq!(staging_spares_for(8, true, true, false), 0);
        assert_eq!(staging_spares_for(8, false, true, true), 0);
    }

    #[test]
    fn smaller_blocks_keep_as_many_bytes_empty() {
        for mb in [64u64, 32, 16, 4] {
            let mut pool: Pool<u32> = Pool::new(SPARE_KEPT);
            pool.block = mb << 20;
            for i in 0..1100 {
                pool.add(i, 0);
            }
            pool.reclaim(0, SPARE_KEPT, true);
            assert_eq!(pool.blocks() as u64 * pool.size(), SPARE_KEPT as u64 * BLOCK);
            pool.reclaim(0, SPARE, true);
            assert_eq!(pool.blocks() as u64 * pool.size(), SPARE as u64 * BLOCK);
        }
        // And the texture pool's own size, whatever `VICTORY_TEXTURE_BLOCK_MB` says.
        let mut pool: Pool<u32> = Pool::new(SPARE_KEPT);
        pool.block = texture_block();
        assert_eq!(pool.scale() as u64 * texture_block(), BLOCK);
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add(i, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2 };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data) = staging(host, 4096).unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    #[test]
    fn stepped_down_staging_blocks_fit_smaller_slices_and_reclaim() {
        let mut pool: Pool<u32> = Pool::new(STAGING_KEPT);
        let (piece, mem, _) = pool.take_sized(4 << 20, 512, 0, || Some((7, 16 << 20))).unwrap();
        assert_eq!(mem, 7);
        assert_eq!(pool.total_bytes(), 16 << 20);
        pool.give(piece, 0);
        let freed = pool.reclaim(REST, 0, true);
        assert_eq!(freed, vec![7]);
        assert_eq!(pool.total_bytes(), 0);
    }
}
