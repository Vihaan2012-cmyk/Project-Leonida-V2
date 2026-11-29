//! The console's tile mapping call, `ID3D12CommandQueue` slot 31 (`MapTilesX`).
//!
//! Measured statically from the title's streaming page mapper (rva 0xf2c470) and the pool set-up that makes its
//! arguments (rva 0x1e6c110); nothing was run. The call is `(count, regions, pool, pool_tiles, 0)`:
//!
//! - `pool` is the CPU address of the pool the title made with `XMemVirtualAlloc` and filled with
//!   `XMemMapPhysicalPages`, the address it registered with device slot 74. Tile `i` of the pool is the 64 KiB at
//!   `pool + i * 64 KiB`, so the pool is the heap the tiles come from.
//! - `pool_tiles` is the pool's size in 64 KiB tiles as the title keeps it (read from a 16-bit slice of its size
//!   word, so possibly only the low bits); it is not enforced.
//! - `regions` is `count` records of 0x18 bytes: `u64 address` of the first tile (the GPU view of the title's
//!   paging range, `base + page * 64 KiB`), `u32 entries`, 4 bytes of padding, `u64` pointer to the entries.
//! - An entry is 12 bytes, `u32 kind, u32 tile, u32 count`. Kind 1 shows `count` pool tiles starting at `tile`;
//!   kind 2 shows nothing for `count` tiles (the tile word is 0). The entries of a region cover consecutive
//!   tiles from its address. The title only makes kind 1 entries with `count` 1 and kind 2 entries that span the
//!   whole range it frees.
//!
//! The arrays live on the caller's stack or heap and are freed when the call returns, so the queue copies them
//! at the call and applies them in queue order.

use std::ffi::c_void;

use crate::com;

/// The size of a tile, and of every address and length here.
pub const TILE: u64 = 64 * 1024;

pub const KIND_MAP: u32 = 1;
pub const KIND_NULL: u32 = 2;

/// Most regions, entries or tiles one call is believed to carry; anything larger is taken as a wrong layout.
const MAX_REGIONS: u32 = 1 << 20;
const MAX_ENTRIES: u32 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileEntry {
    pub kind: u32,
    pub tile: u32,
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileRegion {
    pub address: u64,
    pub entries: Vec<TileEntry>,
}

/// One `MapTilesX` call, copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TileMapX {
    pub pool: u64,
    pub pool_tiles: u32,
    pub regions: Vec<TileRegion>,
}

/// One change to the GPU's view, in whole tiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileEdit {
    /// `len` bytes at GPU address `va` show the host memory at `host`.
    Bind { va: u64, host: u64, len: u64 },
    /// `len` bytes at GPU address `va` show nothing.
    Unbind { va: u64, len: u64 },
}

impl TileMapX {
    /// Copies the call's arrays.
    ///
    /// # Safety
    /// `regions` is null or holds `count` readable records, and each record's entry pointer is null or holds
    /// its `entries` entries, as the title's call lays them out.
    pub unsafe fn read(count: u32, regions: *const c_void, pool: u64, pool_tiles: u32) -> TileMapX {
        let mut out = TileMapX {
            pool,
            pool_tiles,
            regions: Vec::new(),
        };
        if regions.is_null() || count == 0 {
            return out;
        }
        if count > MAX_REGIONS {
            com::note_once(format!(
                "MapTilesX with {count} regions is taken as a wrong layout and ignored"
            ));
            return out;
        }
        for k in 0..count as usize {
            // SAFETY: `count` records of 0x18 bytes, as the caller promises.
            let record = unsafe { (regions as *const u8).add(k * 0x18) };
            // SAFETY: the record's three fields.
            let (address, entries, pointer) = unsafe {
                (
                    std::ptr::read_unaligned(record as *const u64),
                    std::ptr::read_unaligned(record.add(8) as *const u32),
                    std::ptr::read_unaligned(record.add(0x10) as *const u64),
                )
            };
            if pointer == 0 || entries == 0 {
                continue;
            }
            if entries > MAX_ENTRIES {
                com::note_once(format!(
                    "a MapTilesX region with {entries} entries is taken as a wrong layout and skipped"
                ));
                continue;
            }
            let list = (0..entries as usize)
                .map(|e| {
                    // SAFETY: `entries` entries of 12 bytes at `pointer`, as the caller promises.
                    let entry = unsafe { (pointer as *const u8).add(e * 12) };
                    // SAFETY: the entry's three words.
                    unsafe {
                        TileEntry {
                            kind: std::ptr::read_unaligned(entry as *const u32),
                            tile: std::ptr::read_unaligned(entry.add(4) as *const u32),
                            count: std::ptr::read_unaligned(entry.add(8) as *const u32),
                        }
                    }
                })
                .collect();
            out.regions.push(TileRegion {
                address,
                entries: list,
            });
        }
        out
    }

    /// The edits the call makes, in order, with neighbouring tiles joined into one edit. Entries of a kind this
    /// layer does not know, and addresses not on a tile boundary, are left out and named in the second value.
    pub fn plan(&self) -> (Vec<TileEdit>, Vec<String>) {
        let mut edits: Vec<TileEdit> = Vec::new();
        let mut problems = Vec::new();
        let mut push = |edit: TileEdit| match (edits.last_mut(), edit) {
            (
                Some(TileEdit::Bind { va, host, len }),
                TileEdit::Bind {
                    va: next_va,
                    host: next_host,
                    len: more,
                },
            ) if *va + *len == next_va && *host + *len == next_host => *len += more,
            (
                Some(TileEdit::Unbind { va, len }),
                TileEdit::Unbind {
                    va: next_va,
                    len: more,
                },
            ) if *va + *len == next_va => *len += more,
            _ => edits.push(edit),
        };
        let pool_ok = self.pool != 0 && self.pool.is_multiple_of(TILE);
        let mut bad_pool = false;
        for region in &self.regions {
            if !region.address.is_multiple_of(TILE) {
                problems.push(format!(
                    "a MapTilesX region at {:#x} is not on a 64 KiB boundary",
                    region.address
                ));
                continue;
            }
            let mut tiles_in = 0u64;
            for entry in &region.entries {
                let va = region.address + tiles_in * TILE;
                let len = u64::from(entry.count) * TILE;
                tiles_in += u64::from(entry.count);
                if entry.count == 0 {
                    continue;
                }
                match entry.kind {
                    KIND_MAP => {
                        if !pool_ok {
                            bad_pool = true;
                            continue;
                        }
                        let host = self.pool + u64::from(entry.tile) * TILE;
                        push(TileEdit::Bind { va, host, len });
                    }
                    KIND_NULL => push(TileEdit::Unbind { va, len }),
                    other => problems.push(format!("a MapTilesX entry of kind {other} is ignored")),
                }
            }
        }
        if bad_pool {
            problems.push(format!(
                "a MapTilesX pool at {:#x} is not a 64 KiB aligned address",
                self.pool
            ));
        }
        (edits, problems)
    }
}

/// What applies a tile edit: the GPU address space over the title's memory.
pub trait TileBinder {
    fn bind(&mut self, va: u64, host: u64, len: u64) -> Result<(), String>;
    fn unbind(&mut self, va: u64, len: u64) -> Result<(), String>;
}

/// Applies the call through `binder`; returns what could not be applied.
pub fn apply(map: &TileMapX, binder: &mut dyn TileBinder) -> Vec<String> {
    let (edits, mut problems) = map.plan();
    for edit in edits {
        let result = match edit {
            TileEdit::Bind { va, host, len } => binder.bind(va, host, len),
            TileEdit::Unbind { va, len } => binder.unbind(va, len),
        };
        if let Err(e) = result {
            problems.push(e);
        }
    }
    problems
}

/// The GPU address space as a binder. A tile's host memory must be committed, or the import would fault, so a
/// tile whose pool memory is not there is reported and left alone. Nothing is marked hot: a view that names the
/// tiles does that when the GPU reads them.
impl TileBinder for crate::memory::AddressSpace {
    fn bind(&mut self, va: u64, host: u64, len: u64) -> Result<(), String> {
        if !crate::resource::host::backed(host, len, false) {
            return Err(format!(
                "MapTilesX tiles at {va:#x}+{len:#x}: the pool memory at {host:#x} is not committed"
            ));
        }
        self.map_host_at(va, host, len, crate::memory::SyncPolicy::Scanned)
            .map_err(|e| format!("MapTilesX cannot show {host:#x}+{len:#x} at {va:#x}: {e}"))?;
        Ok(())
    }

    fn unbind(&mut self, va: u64, len: u64) -> Result<(), String> {
        self.unmap(va, len)
            .map_err(|e| format!("MapTilesX cannot clear {va:#x}+{len:#x}: {e}"))
    }
}

/// Applies `map` to `space` as one batch of sparse binds. Memory the device cannot back is left unbound and
/// retried later, as for the title's own mappings. Returns what could not be applied.
pub fn apply_to_space(map: &TileMapX, space: &mut crate::memory::AddressSpace) -> Vec<String> {
    space.begin_batch();
    let mut problems = space.lenient(|s| apply(map, s));
    if let Err(e) = space.end_batch() {
        problems.push(format!("MapTilesX could not bind its tiles: {e}"));
    }
    problems
}

#[cfg(test)]
#[path = "tilex_tests.rs"]
mod tests;
