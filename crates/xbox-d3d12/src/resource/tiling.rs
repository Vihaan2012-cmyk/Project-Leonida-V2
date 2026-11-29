//! The console's tiled surface addressing: GFX10 (RDNA2, with the RB+ pipe layout) `SW_4KB_S` and `SW_64KB_D`.
//!
//! A swizzle mode names, for each address bit of a tile from bit 0 up, which bit of x or y it is. The tables
//! below hold that for one element size each (1, 2, 4, 8 and 16 bytes: an entry of 0 is a byte inside the
//! element, a positive `n` is bit `n - 1` of x, a negative `-n` bit `n - 1` of y), as the public addrlib pattern
//! tables for these two modes give them, and as validated against the textures of the game package
//! (`docs/specs/textures.md`). Neither mode here uses the pipe/bank XOR, so a tile is a pure bit permutation.

/// The swizzle mode numbers a description's layout field carries as `0x100 | mode`, in AMD's address library
/// order. The title's own dictionary textures store the 4 KiB `S` tile as 5 and linear as 0
/// (`assets::texture::dict`, measured); the other numbers follow the same enumeration.
pub mod swizzle {
    pub const LINEAR: u8 = 0;
    pub const SW_256B_S: u8 = 1;
    pub const SW_256B_D: u8 = 2;
    pub const SW_4KB_S: u8 = 5;
    pub const SW_64KB_S: u8 = 9;
    pub const SW_64KB_D: u8 = 10;
    pub const SW_64KB_Z_X: u8 = 24;
    pub const SW_64KB_R_X: u8 = 27;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TileMode {
    Sw4kS,
    Sw64kD,
    /// The 256-byte tiles of the `S` and `D` families: the first eight address bits of their 4 KiB and 64 KiB
    /// patterns, the micro tile the larger tiles are made of. Measured on no game texture yet; the title asks
    /// for `256B_D` (mode 2) at one site.
    Sw256S,
    Sw256D,
}

const PATTERNS_4K: [[i8; 12]; 5] = [
    [1, 2, 3, 4, -1, -2, -3, -4, -5, 5, -6, 6],
    [0, 1, 2, 3, -1, -2, -3, 4, -4, 5, -5, 6],
    [0, 0, 1, 2, -1, -2, -3, 3, -4, 4, -5, 5],
    [0, 0, 0, 1, -1, -2, 2, 3, -3, 4, -4, 5],
    [0, 0, 0, 0, -1, -2, 1, 2, -3, 3, -4, 4],
];

const PATTERNS_64K: [[i8; 16]; 5] = [
    [1, 2, 3, -2, -1, -3, 4, -4, -5, 5, -6, 6, -7, 7, -8, 8],
    [0, 1, 2, 3, -1, -2, -3, 4, -4, 5, -5, 6, -6, 7, -7, 8],
    [0, 0, 1, 2, -1, -2, 3, -3, -4, 4, -5, 5, -6, 6, -7, 7],
    [0, 0, 0, 1, -1, 2, 3, -2, -3, 4, -4, 5, -5, 6, -6, 7],
    [0, 0, 0, 0, 1, -1, 2, -2, -3, 3, -4, 4, -5, 5, -6, 6],
];

impl TileMode {
    /// The mode of a swizzle number, for the two modes whose equations are measured.
    pub fn from_swizzle(number: u8) -> Option<TileMode> {
        match number {
            swizzle::SW_4KB_S => Some(TileMode::Sw4kS),
            swizzle::SW_64KB_D => Some(TileMode::Sw64kD),
            swizzle::SW_256B_S => Some(TileMode::Sw256S),
            swizzle::SW_256B_D => Some(TileMode::Sw256D),
            _ => None,
        }
    }

    pub fn swizzle(self) -> u8 {
        match self {
            TileMode::Sw4kS => swizzle::SW_4KB_S,
            TileMode::Sw64kD => swizzle::SW_64KB_D,
            TileMode::Sw256S => swizzle::SW_256B_S,
            TileMode::Sw256D => swizzle::SW_256B_D,
        }
    }

    pub fn tile_bytes(self) -> u64 {
        match self {
            TileMode::Sw4kS => 4096,
            TileMode::Sw64kD => 65536,
            TileMode::Sw256S | TileMode::Sw256D => 256,
        }
    }

    /// How many mips at the end of a chain can share one tile.
    pub fn max_tail_mips(self) -> u32 {
        match self {
            TileMode::Sw4kS => 8,
            TileMode::Sw64kD => 12,
            TileMode::Sw256S | TileMode::Sw256D => 0,
        }
    }

    fn pattern(self, element_bytes: u32) -> Option<&'static [i8]> {
        let row = match element_bytes {
            1 => 0,
            2 => 1,
            4 => 2,
            8 => 3,
            16 => 4,
            _ => return None,
        };
        Some(match self {
            TileMode::Sw4kS => &PATTERNS_4K[row],
            TileMode::Sw64kD => &PATTERNS_64K[row],
            TileMode::Sw256S => &PATTERNS_4K[row][..8],
            TileMode::Sw256D => &PATTERNS_64K[row][..8],
        })
    }
}

/// One surface level stored tile after tile, rows of tiles left to right.
#[derive(Debug, Clone, Copy)]
pub struct Tiled2D {
    pattern: &'static [i8],
    mode: TileMode,
    element_bytes: u32,
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
    tiles_x: u64,
    size: u64,
}

impl Tiled2D {
    /// `width` and `height` count elements (blocks, for compressed formats).
    pub fn new(mode: TileMode, element_bytes: u32, width: u32, height: u32) -> Option<Tiled2D> {
        if width == 0 || height == 0 {
            return None;
        }
        let pattern = mode.pattern(element_bytes)?;
        let x_bits = pattern.iter().filter(|p| **p > 0).count() as u32;
        let y_bits = pattern.iter().filter(|p| **p < 0).count() as u32;
        let (tile_width, tile_height) = (1u32 << x_bits, 1u32 << y_bits);
        let tiles_x = u64::from(width.div_ceil(tile_width));
        let tiles_y = u64::from(height.div_ceil(tile_height));
        Some(Tiled2D {
            pattern,
            mode,
            element_bytes,
            width,
            height,
            tile_width,
            tile_height,
            tiles_x,
            size: tiles_x * tiles_y * mode.tile_bytes(),
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Elements across and down one tile.
    pub fn tile_extent(&self) -> (u32, u32) {
        (self.tile_width, self.tile_height)
    }

    /// The byte offset of the element inside its own tile.
    pub fn intra_offset(&self, x: u32, y: u32) -> u64 {
        let mut offset = 0u64;
        for (bit, source) in self.pattern.iter().enumerate() {
            let value = match *source {
                0 => 0,
                s if s > 0 => (x >> (s - 1)) & 1,
                s => (y >> (-s - 1)) & 1,
            };
            offset |= u64::from(value) << bit;
        }
        offset
    }

    /// The byte offset of the element at (`x`, `y`) in the surface.
    pub fn offset(&self, x: u32, y: u32) -> Option<u64> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let tile = u64::from(y / self.tile_height) * self.tiles_x + u64::from(x / self.tile_width);
        Some(tile * self.mode.tile_bytes() + self.intra_offset(x, y))
    }

    fn copy(&self, from: &[u8], to: &mut [u8], pitch: usize, to_tiled: bool) -> bool {
        let element = self.element_bytes as usize;
        let row = self.width as usize * element;
        if pitch < row {
            return false;
        }
        let linear_len = (self.height as usize - 1) * pitch + row;
        let (linear_ok, tiled_ok) = if to_tiled {
            (from.len() >= linear_len, to.len() as u64 >= self.size)
        } else {
            (to.len() >= linear_len, from.len() as u64 >= self.size)
        };
        if !linear_ok || !tiled_ok {
            return false;
        }
        let swizzle = self.swizzle();
        let size = (self.width, self.height);
        if to_tiled {
            swizzle.walk(0, (0, 0), size, pitch, |tiled, linear, len| {
                move_run(&mut to[tiled..tiled + len], &from[linear..linear + len]);
            });
        } else {
            swizzle.walk(0, (0, 0), size, pitch, |tiled, linear, len| {
                move_run(&mut to[linear..linear + len], &from[tiled..tiled + len]);
            });
        }
        true
    }

    /// The tile's address bits as lookup tables, for walking many elements of this surface.
    pub(crate) fn swizzle(&self) -> Swizzle {
        let element = self.element_bytes as usize;
        // No pattern mode here uses the pipe/bank XOR, so an element's offset is the x bits' share and the y
        // bits' share or-ed together.
        let x: Vec<u32> = (0..self.tile_width)
            .map(|x| self.intra_offset(x, 0) as u32)
            .collect();
        let y: Vec<u32> = (0..self.tile_height)
            .map(|y| self.intra_offset(0, y) as u32)
            .collect();
        let mut run = 1u32;
        while run < self.tile_width
            && (run..2 * run).all(|at| x[at as usize] as usize == at as usize * element)
        {
            run *= 2;
        }
        Swizzle {
            x,
            y,
            run,
            element,
            tile_width: self.tile_width,
            tile_height: self.tile_height,
            tile_bytes: self.mode.tile_bytes() as usize,
            tiles_x: self.tiles_x as usize,
        }
    }

    /// Lays linear rows `pitch` bytes apart out into `tiled`. False, and nothing written, if a buffer is short.
    pub fn tile(&self, linear: &[u8], tiled: &mut [u8], pitch: usize) -> bool {
        self.copy(linear, tiled, pitch, true)
    }

    pub fn detile(&self, tiled: &[u8], linear: &mut [u8], pitch: usize) -> bool {
        self.copy(tiled, linear, pitch, false)
    }
}

/// One tile's addressing as two tables, so no address is worked out bit by bit: the offset of an element inside
/// its tile is `x[x % tile_width] | y[y % tile_height]`.
pub(crate) struct Swizzle {
    x: Vec<u32>,
    y: Vec<u32>,
    /// Elements in a row that sit next to each other in the tile (a power of two, aligned): the most one copy
    /// can move.
    run: u32,
    element: usize,
    tile_width: u32,
    tile_height: u32,
    tile_bytes: usize,
    tiles_x: usize,
}

impl Swizzle {
    /// Calls `copy(tiled, linear, bytes)` for every run of elements of the `size` window of the surface that
    /// starts at `origin` elements in: the run is at byte `tiled` of the tiled memory and byte `linear` of the
    /// window's rows, which are `pitch` bytes apart. The surface begins at byte `base` of the tiled memory. It
    /// goes tile by tile, so each tile is read or written while it is hot.
    pub(crate) fn walk(
        &self,
        base: usize,
        origin: (u32, u32),
        size: (u32, u32),
        pitch: usize,
        mut copy: impl FnMut(usize, usize, usize),
    ) {
        let (ox, oy) = origin;
        let (x_end, y_end) = (ox + size.0, oy + size.1);
        let (x_mask, y_mask) = (self.tile_width - 1, self.tile_height - 1);
        let run_mask = self.run - 1;
        for tile_y in oy / self.tile_height..=(y_end - 1) / self.tile_height {
            let rows =
                (tile_y * self.tile_height).max(oy)..((tile_y + 1) * self.tile_height).min(y_end);
            for tile_x in ox / self.tile_width..=(x_end - 1) / self.tile_width {
                let tile =
                    base + (tile_y as usize * self.tiles_x + tile_x as usize) * self.tile_bytes;
                let first = (tile_x * self.tile_width).max(ox);
                let last = ((tile_x + 1) * self.tile_width).min(x_end);
                for y in rows.clone() {
                    let in_row = tile + self.y[(y & y_mask) as usize] as usize;
                    let line = (y - oy) as usize * pitch;
                    let mut x = first;
                    while x < last {
                        let count = (self.run - (x & run_mask)).min(last - x);
                        copy(
                            in_row + self.x[(x & x_mask) as usize] as usize,
                            line + (x - ox) as usize * self.element,
                            count as usize * self.element,
                        );
                        x += count;
                    }
                }
            }
        }
    }
}

/// `to.copy_from_slice(from)`, with the 16-byte run most formats' tiles are made of as a plain register move
/// instead of a call.
#[inline(always)]
pub(crate) fn move_run(to: &mut [u8], from: &[u8]) {
    if let (Ok(to), Ok(from)) = (
        <&mut [u8; 16]>::try_from(&mut *to),
        <&[u8; 16]>::try_from(from),
    ) {
        *to = *from;
    } else {
        to.copy_from_slice(from);
    }
}
