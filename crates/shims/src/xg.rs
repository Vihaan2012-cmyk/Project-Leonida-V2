//! xg_xs.dll: texture layout and swizzle mode helpers.
//!
//! `layout` is the layout computer itself and has no console dependency: sizes, alignments and mip offsets of
//! a texture in the console's tiled swizzle modes. Its rules are the measured ones: the mip chain that
//! 356,413 single-slice 2D texture descriptors, 127 arrays, 567 cubemaps and 3 volumes of the package follow
//! byte for byte (`textures.md`, `textures_arrays.md`).
//!
//! The two exports follow what the executable's call sites measured (decompiled callers at rva 0x3441f0,
//! 0x979c40, 0x16f7100, 0x5121980 for the computer and 0x4ecc940, 0xc4b030 for the suggestion):
//!
//! - `XGSuggestSwizzleMode(desc, 0, &desc.layout)`: the out pointer is the description's layout field (+0x2c)
//!   and nothing is stored after the call, so the answer is written in the field's form, `0x100 | mode`. The
//!   title itself stores `0x100` (swizzle byte 0), `0x100 | byte`, `0x102` (a 1D unordered-access texture) or
//!   `0x10a` (sparse textures) there and calls this only when its swizzle byte is 0xff.
//! - `XGCreateTextureComputer(desc, &computer)`: four call sites. The computer's slots the title uses are 1
//!   (release), 2 (`GetResourceLayout`, see `abi`), 8 (`CopyIntoSubresource(dst, plane, subresource, src, row
//!   pitch, slice pitch)`, the title tiling its texture data; subresource is `slice * mips + mip`), 9
//!   (`CopyFromSubresource(dst, plane, subresource, 0, src, row pitch, slice pitch)`) and 10
//!   (`GetResourceTiling`, the arguments and structures of `ID3D12Device::GetResourceTiling`). Slots 3 to 5
//!   are the public header's size, alignment and mip layout, which the title does not call. Slot 6 is
//!   `GetTexelElementOffsetBytes(plane, mip, x, y, z or slice, sample, &bit offset)`, called by the title's CPU
//!   texture reader at rva 0x5151d98 and 0x5151e7d (x and y in blocks for compressed formats, the offset is
//!   the 64-bit return value); slot 7 answers `E_NOTIMPL`.
//!
//! The description is a `D3D12_RESOURCE_DESC`, measured in the builder at rva 0x4ecc940: dimension (3 for 2D,
//! 4 for 3D) at +0, width (64-bit) at +0x10, height at +0x18, depth or array size (16-bit) at +0x1c, mips (16-bit)
//! at +0x1e, format at +0x20, sample count at +0x24, the layout (`0x100 | swizzle mode`, the field
//! `XGSuggestSwizzleMode` is pointed at) at +0x2c and the D3D12 resource flags at +0x30.
//!
//! Measured: swizzle byte 0 is linear and 5 is the 4 KiB `S` tile (the title's dictionary textures, `assets`).
//! Unmeasured, and so marked with a trace note when reached: the rest of the numbering of swizzle modes (the
//! address library's is used: 10 is `64KB_D`, 27 `64KB_R_X`), the fields of the resource
//! layout structure the title does not read, the tile equations of every mode but `4KB_S` and `64KB_D`
//! (copies in them answer `E_NOTIMPL`) and volumes (no copy), and the console's own rule for a suggested mode.

pub mod abi;
pub mod copy;
pub mod tiling;

pub mod layout {
    use thiserror::Error;
    use xbox_d3d12::resource::tiling::swizzle;

    pub const TILE_256: u32 = 256;
    pub const TILE_4K: u32 = 4096;
    pub const TILE_64K: u32 = 65536;

    #[derive(Debug, Clone, PartialEq, Eq, Error)]
    pub enum LayoutError {
        #[error("invalid texture dimensions {width}x{height}x{depth}")]
        Dimensions { width: u32, height: u32, depth: u32 },
        #[error("mip count {mips} does not fit {width}x{height}")]
        Mips { mips: u32, width: u32, height: u32 },
        #[error("DXGI format {0} has no known element size")]
        Format(u32),
        #[error("unsupported: {0}")]
        Unsupported(&'static str),
    }

    /// A swizzle mode by AMD's address library number, the numbers the console's description carries as
    /// `0x100 | mode` (`xbox_d3d12::resource::tiling::swizzle`, which the detiler reads them with).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SwizzleMode(pub u32);

    impl SwizzleMode {
        pub const LINEAR: SwizzleMode = SwizzleMode(swizzle::LINEAR as u32);
        pub const SW_4KB_S: SwizzleMode = SwizzleMode(swizzle::SW_4KB_S as u32);
        pub const SW_64KB_S: SwizzleMode = SwizzleMode(swizzle::SW_64KB_S as u32);
        pub const SW_64KB_D: SwizzleMode = SwizzleMode(swizzle::SW_64KB_D as u32);
        pub const SW_64KB_Z_X: SwizzleMode = SwizzleMode(swizzle::SW_64KB_Z_X as u32);
        pub const SW_64KB_R_X: SwizzleMode = SwizzleMode(swizzle::SW_64KB_R_X as u32);

        /// The tile this mode stores a texture in, or `None` for linear. The order is the address library's:
        /// linear, 256 B `S D R`, 4 KiB `Z S D R`, 64 KiB `Z S D R`, variable-size `Z S D R`, the 64 KiB `T`
        /// four, the 4 KiB `X` four, the 64 KiB `X` four, the variable-size `X` four, general linear.
        pub fn tile_bytes(self) -> Result<Option<u32>, LayoutError> {
            match self.0 {
                0 | 32 => Ok(None),
                1..=3 => Ok(Some(TILE_256)),
                4..=7 | 20..=23 => Ok(Some(TILE_4K)),
                8..=11 | 16..=19 | 24..=27 => Ok(Some(TILE_64K)),
                _ => Err(LayoutError::Unsupported("variable-size swizzle modes")),
            }
        }
    }

    /// Element size and block edge of a DXGI format.
    pub fn format_info(dxgi: u32) -> Option<(u32, u32)> {
        let info = match dxgi {
            1..=4 => (16, 1),
            5..=8 => (12, 1),
            9..=18 => (8, 1),
            23..=47 | 67 | 87..=93 => (4, 1),
            48..=59 | 85 | 86 | 115 => (2, 1),
            60..=65 => (1, 1),
            70..=72 | 79..=81 => (8, 4),
            73..=78 | 82..=84 | 94..=99 => (16, 4),
            _ => return None,
        };
        Some(info)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Dimension {
        D2,
        D3,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TextureSpec {
        pub dimension: Dimension,
        pub width: u32,
        pub height: u32,
        /// Volume depth; for 2D, the array size (a cube counts its faces here too).
        pub depth: u32,
        /// Zero asks for the full chain.
        pub mips: u32,
        pub format: u32,
        pub cube: bool,
        pub swizzle: SwizzleMode,
    }

    impl TextureSpec {
        pub fn texture_2d(
            width: u32,
            height: u32,
            mips: u32,
            format: u32,
            swizzle: SwizzleMode,
        ) -> Self {
            TextureSpec {
                dimension: Dimension::D2,
                width,
                height,
                depth: 1,
                mips,
                format,
                cube: false,
                swizzle,
            }
        }
    }

    /// One mip level. `size` is one slice's region; the level's whole extent is `size * slices` for arrays.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct MipLayout {
        pub offset: u64,
        pub size: u64,
        /// Distance between slices of this level.
        pub slice_stride: u64,
        pub width_pixels: u32,
        pub height_pixels: u32,
        pub width_elements: u32,
        pub height_elements: u32,
        pub padded_width_elements: u32,
        pub padded_height_elements: u32,
        pub padded_depth: u32,
        pub pitch_bytes: u32,
        /// In the shared tail tile, with the element origin of the level inside it.
        pub in_tail: bool,
        pub tail_x: u32,
        pub tail_y: u32,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ResourceLayout {
        pub size: u64,
        pub alignment: u32,
        pub element_bytes: u32,
        pub block: u32,
        pub slices: u32,
        /// Slices of an array lie inside each level (levels stored one after another) rather than one
        /// after another with each slice holding its whole chain.
        pub mip_major: bool,
        pub first_tail: u32,
        pub tile_width_elements: u32,
        pub tile_height_elements: u32,
        /// Distance between array slices of a slice-major resource (each slice holds its whole chain); zero
        /// for the mip-major arrays of the package.
        pub slice_bytes: u64,
        pub mips: Vec<MipLayout>,
    }

    const TILE_ORIGIN: [(u32, u32); 5] = [(16, 16), (16, 8), (8, 8), (8, 4), (4, 4)];
    const VOLUME_TILE: [(u32, u32, u32); 5] =
        [(16, 16, 16), (8, 16, 16), (8, 16, 8), (8, 8, 8), (4, 8, 8)];

    fn align(value: u64, to: u64) -> u64 {
        value.div_ceil(to) * to
    }

    fn levels(width: u32, height: u32, depth: u32) -> u32 {
        32 - width.max(height).max(depth).leading_zeros()
    }

    /// The Gfx10 chain of one 2D slice: standalone mips smallest first, the last few sharing a tile.
    fn compact(
        width: u32,
        height: u32,
        mips: u32,
        element: u32,
        block: u32,
        tile: u32,
    ) -> Result<(u64, u32, u32, u32, Vec<MipLayout>), LayoutError> {
        if !matches!(element, 1 | 2 | 4 | 8 | 16) {
            return Err(LayoutError::Unsupported(
                "element sizes of 3 or 12 bytes in tiled modes",
            ));
        }
        let log = element.trailing_zeros();
        // A 256-byte tile has no mip tail: every level is padded to whole tiles of its own.
        let (half_bits, max_tail) = match tile {
            TILE_256 => (4, 0),
            TILE_4K => (6, 8),
            _ => (8, 12),
        };
        let bw = 1u32 << (half_bits - log / 2);
        let bh = 1u32 << (half_bits - log.div_ceil(2));
        let (mw, mh) = TILE_ORIGIN[log as usize];
        let ew = width.div_ceil(block);
        let eh = height.div_ceil(block);

        let mut tail = mips;
        let mut out: Vec<MipLayout> = Vec::new();
        for i in 0..mips {
            let wc = ((ew + (1 << i) - 1) >> i).max(1);
            let hc = ((eh + (1 << i) - 1) >> i).max(1);
            if mips > 1 && wc <= bw / 2 && hc <= bh && mips - i <= max_tail {
                tail = i;
                break;
            }
            let pw = wc.div_ceil(bw) * bw;
            let ph = hc.div_ceil(bh) * bh;
            out.push(MipLayout {
                offset: 0,
                size: u64::from(pw) * u64::from(ph) * u64::from(element),
                slice_stride: 0,
                width_pixels: (width >> i).max(1),
                height_pixels: (height >> i).max(1),
                width_elements: wc,
                height_elements: hc,
                padded_width_elements: pw,
                padded_height_elements: ph,
                padded_depth: 1,
                pitch_bytes: pw * element,
                in_tail: false,
                tail_x: 0,
                tail_y: 0,
            });
        }
        let mut off = if tail < mips { u64::from(tile) } else { 0 };
        for mip in out.iter_mut().rev() {
            mip.offset = off;
            mip.slice_stride = mip.size;
            off += mip.size;
        }
        for i in tail..mips {
            let entry = max_tail - 1 - (i - tail);
            let moff: u32 = if entry > 6 { 16 << entry } else { entry << 8 };
            let (mut x, mut y) = (0, 0);
            for bit in 0..6 {
                x |= ((moff >> (9 + 2 * bit)) & 1) << bit;
                y |= ((moff >> (8 + 2 * bit)) & 1) << bit;
            }
            out.push(MipLayout {
                offset: 0,
                size: u64::from(tile),
                slice_stride: u64::from(tile),
                width_pixels: (width >> i).max(1),
                height_pixels: (height >> i).max(1),
                width_elements: ((ew + (1 << i) - 1) >> i).max(1),
                height_elements: ((eh + (1 << i) - 1) >> i).max(1),
                padded_width_elements: bw,
                padded_height_elements: bh,
                padded_depth: 1,
                pitch_bytes: bw * element,
                in_tail: true,
                tail_x: x * mw,
                tail_y: y * mh,
            });
        }
        Ok((off, tail, bw, bh, out))
    }

    fn linear(spec: &TextureSpec, element: u32, block: u32, mips: u32) -> ResourceLayout {
        let mut out = Vec::new();
        let mut off = 0u64;
        let depth = if spec.dimension == Dimension::D3 {
            spec.depth
        } else {
            1
        };
        for i in 0..mips {
            let wc = (spec.width.div_ceil(block) >> i).max(1);
            let hc = (spec.height.div_ceil(block) >> i).max(1);
            let d = (depth >> i).max(1);
            let pitch = align(u64::from(wc) * u64::from(element), 256);
            let slice = pitch * u64::from(hc);
            out.push(MipLayout {
                offset: off,
                size: slice * u64::from(d),
                slice_stride: slice,
                width_pixels: (spec.width >> i).max(1),
                height_pixels: (spec.height >> i).max(1),
                width_elements: wc,
                height_elements: hc,
                padded_width_elements: (pitch / u64::from(element)) as u32,
                padded_height_elements: hc,
                padded_depth: d,
                pitch_bytes: pitch as u32,
                in_tail: false,
                tail_x: 0,
                tail_y: 0,
            });
            off += slice * u64::from(d);
        }
        let slices = if spec.dimension == Dimension::D2 {
            spec.depth * if spec.cube { 6 } else { 1 }
        } else {
            1
        };
        // Linear arrays hold one whole chain per slice.
        let chain = off;
        ResourceLayout {
            size: align(chain * u64::from(slices), 256),
            alignment: 256,
            element_bytes: element,
            block,
            slices,
            mip_major: false,
            first_tail: mips,
            tile_width_elements: 0,
            tile_height_elements: 0,
            slice_bytes: chain,
            mips: out,
        }
    }

    /// Lays a texture out in its swizzle mode.
    pub fn compute(spec: &TextureSpec) -> Result<ResourceLayout, LayoutError> {
        let (width, height, depth) = (spec.width, spec.height, spec.depth.max(1));
        if width == 0
            || height == 0
            || spec.depth == 0
            || width > 16384
            || height > 16384
            || depth > 16384
        {
            return Err(LayoutError::Dimensions {
                width,
                height,
                depth: spec.depth,
            });
        }
        let (element, block) = format_info(spec.format).ok_or(LayoutError::Format(spec.format))?;
        let full = if spec.dimension == Dimension::D3 {
            levels(width, height, depth)
        } else {
            levels(width, height, 1)
        };
        let mips = if spec.mips == 0 { full } else { spec.mips };
        if mips > full {
            return Err(LayoutError::Mips {
                mips,
                width,
                height,
            });
        }
        if spec.cube && (spec.dimension != Dimension::D2 || width != height) {
            return Err(LayoutError::Unsupported(
                "cube textures that are not square 2D",
            ));
        }
        let Some(tile) = spec.swizzle.tile_bytes()? else {
            return Ok(linear(spec, element, block, mips));
        };
        match spec.dimension {
            Dimension::D3 => {
                if mips != 1 {
                    return Err(LayoutError::Unsupported(
                        "tiled volumes with more than one mip",
                    ));
                }
                if block != 1 || tile != TILE_4K {
                    return Err(LayoutError::Unsupported(
                        "block-compressed or 64 KiB tiled volumes",
                    ));
                }
                let (bw, bh, bd) = VOLUME_TILE[element.trailing_zeros() as usize];
                let (pw, ph, pd) = (
                    width.div_ceil(bw) * bw,
                    height.div_ceil(bh) * bh,
                    depth.div_ceil(bd) * bd,
                );
                let z_stride = u64::from(pw / bw) * u64::from(ph / bh) * u64::from(TILE_4K);
                let size = u64::from(pd / bd) * z_stride;
                Ok(ResourceLayout {
                    size,
                    alignment: TILE_4K,
                    element_bytes: element,
                    block,
                    slices: 1,
                    mip_major: false,
                    first_tail: 1,
                    tile_width_elements: bw,
                    tile_height_elements: bh,
                    slice_bytes: size,
                    mips: vec![MipLayout {
                        offset: 0,
                        size,
                        slice_stride: z_stride,
                        width_pixels: width,
                        height_pixels: height,
                        width_elements: width,
                        height_elements: height,
                        padded_width_elements: pw,
                        padded_height_elements: ph,
                        padded_depth: pd,
                        pitch_bytes: pw * element,
                        in_tail: false,
                        tail_x: 0,
                        tail_y: 0,
                    }],
                })
            }
            Dimension::D2 => {
                let (slice_size, tail, bw, bh, mut chain) =
                    compact(width, height, mips, element, block, tile)?;
                let slices = spec.depth * if spec.cube { 6 } else { 1 };
                if slices == 1 {
                    return Ok(ResourceLayout {
                        size: slice_size,
                        alignment: tile,
                        element_bytes: element,
                        block,
                        slices,
                        mip_major: false,
                        first_tail: tail,
                        tile_width_elements: bw,
                        tile_height_elements: bh,
                        slice_bytes: slice_size,
                        mips: chain,
                    });
                }
                if spec.cube {
                    return Ok(ResourceLayout {
                        size: slice_size * u64::from(slices),
                        alignment: tile,
                        element_bytes: element,
                        block,
                        slices,
                        mip_major: false,
                        first_tail: tail,
                        tile_width_elements: bw,
                        tile_height_elements: bh,
                        slice_bytes: slice_size,
                        mips: chain,
                    });
                }
                // Arrays: every level holds all slices, the shared tail first.
                let count = u64::from(slices);
                let mut off = if (tail as usize) < chain.len() {
                    count * u64::from(tile)
                } else {
                    0
                };
                for mip in chain[..tail as usize].iter_mut().rev() {
                    mip.offset = off;
                    mip.slice_stride = mip.size;
                    off += count * mip.size;
                }
                for mip in &mut chain[tail as usize..] {
                    mip.offset = 0;
                    mip.slice_stride = u64::from(tile);
                }
                Ok(ResourceLayout {
                    size: off,
                    alignment: tile,
                    element_bytes: element,
                    block,
                    slices,
                    mip_major: true,
                    first_tail: tail,
                    tile_width_elements: bw,
                    tile_height_elements: bh,
                    slice_bytes: 0,
                    mips: chain,
                })
            }
        }
    }

    /// The layout `XGCreateTextureComputer` answers: arrays are slice-major (each slice holds its whole chain,
    /// the title addresses slice `s` of mip `m` as `s * plane stride + mip offset`), where the package's
    /// arrays are mip-major.
    pub fn compute_slice_major(spec: &TextureSpec) -> Result<ResourceLayout, LayoutError> {
        let layout = compute(spec)?;
        if !layout.mip_major {
            return Ok(layout);
        }
        let one = compute(&TextureSpec { depth: 1, ..*spec })?;
        Ok(ResourceLayout {
            size: one.size * u64::from(layout.slices),
            slices: layout.slices,
            slice_bytes: one.size,
            ..one
        })
    }

    /// Render targets and unordered access views, which the console wants in the 64 KiB `R_X` mode.
    pub const BIND_RENDER_TARGET: u32 = 0x20;
    pub const BIND_DEPTH_STENCIL: u32 = 0x40;
    pub const BIND_UNORDERED_ACCESS: u32 = 0x80;

    /// A mode for a texture whose own mode the title leaves open.
    ///
    /// Measured: the package's textures are `4KB_S` (the small and middling ones) or `64KB_D`; what picks
    /// between them is not known, so a chain of one 4 KiB tile or a footprint under 64 KiB takes the first
    /// and larger ones the second. Surfaces the GPU writes take `64KB_R_X`, depth the `Z` mode: both are
    /// choices, not measurements.
    pub fn suggest_swizzle_mode(spec: &TextureSpec, bind_flags: u32) -> SwizzleMode {
        if bind_flags & BIND_DEPTH_STENCIL != 0 {
            return SwizzleMode::SW_64KB_Z_X;
        }
        if bind_flags & (BIND_RENDER_TARGET | BIND_UNORDERED_ACCESS) != 0 {
            return SwizzleMode::SW_64KB_R_X;
        }
        let small = TextureSpec {
            swizzle: SwizzleMode::SW_4KB_S,
            ..*spec
        };
        match compute(&small) {
            Ok(l) if l.size >= u64::from(TILE_64K) => SwizzleMode::SW_64KB_D,
            _ => SwizzleMode::SW_4KB_S,
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    use super::abi::{self, MipOut, ResourceOut};
    use super::copy;
    use super::layout::{self, Dimension, LayoutError, ResourceLayout, SwizzleMode, TextureSpec};
    use super::tiling;
    use crate::trace::note;

    pub const S_OK: i32 = 0;
    pub const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
    pub const E_POINTER: i32 = 0x8000_4003_u32 as i32;
    pub const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;

    static LAYOUT_NOTE: AtomicBool = AtomicBool::new(false);
    static SUGGEST_NOTE: AtomicBool = AtomicBool::new(false);
    static COPY_NOTE: AtomicBool = AtomicBool::new(false);
    static TEXEL_NOTE: AtomicBool = AtomicBool::new(false);
    static UNKNOWN_SLOTS: AtomicU32 = AtomicU32::new(0);

    fn note_once(flag: &AtomicBool, text: &str) {
        if !flag.swap(true, Ordering::Relaxed) {
            note(text.to_string());
        }
    }

    const SLOTS: usize = 32;

    /// The console's `D3D12_RESOURCE_DESC`, with the swizzle mode where the PC's has its layout.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct TextureDesc {
        pub dimension: u32,
        pub _pad: u32,
        pub alignment: u64,
        pub width: u64,
        pub height: u32,
        pub depth_or_array: u16,
        pub mip_levels: u16,
        pub format: u32,
        pub sample_count: u32,
        pub sample_quality: u32,
        pub swizzle: u32,
        pub flags: u32,
    }

    /// `D3D12_RESOURCE_DIMENSION_TEXTURE3D`.
    const DIMENSION_3D: u32 = 4;
    const FLAG_RENDER_TARGET: u32 = 0x1;
    const FLAG_DEPTH_STENCIL: u32 = 0x2;
    const FLAG_UNORDERED_ACCESS: u32 = 0x4;
    /// The layout field of a description holds `0x100 | mode` for a console swizzle mode.
    const LAYOUT_MODE_BIT: u32 = 0x100;

    impl TextureDesc {
        /// A swizzle field the caller wrote itself carries bit 8 (`0x100 | mode`); anything else is open.
        fn explicit_mode(&self) -> Option<SwizzleMode> {
            (self.swizzle & LAYOUT_MODE_BIT != 0).then_some(SwizzleMode(self.swizzle & 0xFF))
        }

        /// The D3D12 flags as the bind flags the swizzle rule takes.
        fn bind_flags(&self) -> u32 {
            let mut bind = 0;
            if self.flags & FLAG_RENDER_TARGET != 0 {
                bind |= layout::BIND_RENDER_TARGET;
            }
            if self.flags & FLAG_DEPTH_STENCIL != 0 {
                bind |= layout::BIND_DEPTH_STENCIL;
            }
            if self.flags & FLAG_UNORDERED_ACCESS != 0 {
                bind |= layout::BIND_UNORDERED_ACCESS;
            }
            bind
        }

        fn dimension(&self) -> Dimension {
            if self.dimension == DIMENSION_3D {
                Dimension::D3
            } else {
                Dimension::D2
            }
        }

        fn spec(&self, swizzle: SwizzleMode) -> TextureSpec {
            TextureSpec {
                dimension: self.dimension(),
                width: u32::try_from(self.width).unwrap_or(u32::MAX),
                height: self.height,
                depth: u32::from(self.depth_or_array.max(1)),
                mips: u32::from(self.mip_levels),
                format: self.format,
                cube: false,
                swizzle,
            }
        }
    }

    struct Texture {
        layout: ResourceLayout,
        spec: TextureSpec,
        dimension: u32,
    }

    #[repr(C)]
    pub struct Computer {
        vtable: *const [usize; SLOTS],
        references: AtomicU32,
        texture: Option<Texture>,
    }

    fn texture<'a>(this: *mut Computer) -> Option<&'a Texture> {
        // SAFETY: `this` is a computer this module made; the table keeps it alive until its last release.
        unsafe { (*this).texture.as_ref() }
    }

    extern "win64" fn add_ref(this: *mut Computer) -> u32 {
        // SAFETY: as above.
        unsafe { (*this).references.fetch_add(1, Ordering::AcqRel) + 1 }
    }

    extern "win64" fn release(this: *mut Computer) -> u32 {
        // SAFETY: as above.
        let left = unsafe { (*this).references.fetch_sub(1, Ordering::AcqRel) } - 1;
        if left == 0 {
            // SAFETY: the last reference of a boxed computer.
            drop(unsafe { Box::from_raw(this) });
        }
        left
    }

    /// Slot 2: the whole resource's layout.
    extern "win64" fn get_resource_layout(this: *mut Computer, out: *mut ResourceOut) -> i32 {
        if out.is_null() {
            return E_POINTER;
        }
        let Some(texture) = texture(this) else {
            return E_NOTIMPL;
        };
        let Some(head) = abi::resource_out(&texture.layout, texture.dimension) else {
            return E_INVALIDARG;
        };
        let used = abi::resource_bytes(texture.layout.mips.len());
        // SAFETY: only the header, the leading plane's header and the levels in use are written, so a
        // caller's structure is not overrun past what it holds for them.
        unsafe {
            std::ptr::copy_nonoverlapping(
                std::ptr::from_ref(&*head).cast::<u8>(),
                out.cast::<u8>(),
                used,
            )
        };
        note_once(
            &LAYOUT_NOTE,
            "xg_xs: texture computer slot 2 wrote the resource layout (mip entries 0x70 bytes, plane 0x6c8; fields other than size, offset, 2D size, pitch and slice stride are unmeasured)",
        );
        S_OK
    }

    /// Slot 3, `GetResourceSizeBytes()`: slots 3 to 5 follow the public header's order, which the title does
    /// not call.
    extern "win64" fn get_resource_size_bytes(this: *mut Computer) -> u64 {
        texture(this).map_or(0, |t| t.layout.size)
    }

    /// Slot 4, `GetResourceBaseAlignmentBytes()`.
    extern "win64" fn get_base_alignment_bytes(this: *mut Computer) -> u32 {
        texture(this).map_or(0, |t| t.layout.alignment)
    }

    /// Slot 5, `GetMipLayout(plane, mip, out)`.
    extern "win64" fn get_mip_layout(
        this: *mut Computer,
        plane: u32,
        mip: u32,
        out: *mut MipOut,
    ) -> i32 {
        if out.is_null() {
            return E_POINTER;
        }
        let Some(texture) = texture(this) else {
            return E_NOTIMPL;
        };
        if plane != 0 || mip as usize >= texture.layout.mips.len() {
            return E_INVALIDARG;
        }
        // SAFETY: the caller's out structure.
        unsafe { out.write_unaligned(abi::mip_out(&texture.layout, mip as usize)) };
        S_OK
    }

    /// Slot 6, `GetTexelElementOffsetBytes(plane, mip, x, y, z or array slice, sample, bit offset)`: the byte
    /// offset of one element (a block for compressed formats) from the start of the texture memory. The title's
    /// CPU texture reader adds it to the texture's address and reads through the sum, so a failed lookup answers
    /// offset 0, not a status.
    extern "win64" fn get_texel_element_offset_bytes(
        this: *mut Computer,
        plane: u32,
        mip: u32,
        x: u64,
        y: u32,
        z: u32,
        _sample: u32,
        bit_offset: *mut u32,
    ) -> u64 {
        if !bit_offset.is_null() {
            // SAFETY: the caller's out value.
            unsafe { bit_offset.write_unaligned(0) };
        }
        let Some(texture) = texture(this) else {
            return 0;
        };
        let levels = texture.layout.mips.len() as u32;
        let volume = texture.spec.dimension == Dimension::D3;
        let (subresource, depth, slice_ok) = if volume {
            (mip, z, true)
        } else {
            (
                z.saturating_mul(levels).saturating_add(mip),
                0,
                z < texture.layout.slices.max(1),
            )
        };
        let found = if plane != 0 || mip >= levels || !slice_ok {
            None
        } else {
            copy::texel_offset(
                &texture.layout,
                texture.spec.swizzle,
                texture.spec.dimension,
                subresource,
                u32::try_from(x).unwrap_or(u32::MAX),
                y,
                depth,
            )
            .ok()
        };
        found.unwrap_or_else(|| {
            note_once(
                &TEXEL_NOTE,
                "xg_xs: GetTexelElementOffsetBytes had a subresource it cannot place (plane, mip, slice out of range, or a tiled volume or unmeasured mode); answered offset 0",
            );
            0
        })
    }

    fn copy_status(result: Result<(), copy::CopyError>) -> i32 {
        match result {
            Ok(()) => S_OK,
            Err(error @ (copy::CopyError::Mode(_) | copy::CopyError::Volume)) => {
                note_once(
                    &COPY_NOTE,
                    &format!("xg_xs: texture copy not done: {error}"),
                );
                E_NOTIMPL
            }
            Err(_) => E_INVALIDARG,
        }
    }

    /// Bytes the caller's tiled memory can be taken to span: the resource.
    fn tiled_len(texture: &Texture) -> usize {
        usize::try_from(texture.layout.size).unwrap_or(usize::MAX)
    }

    /// Bytes of row-major memory a subresource spans at the given pitches.
    fn linear_len(texture: &Texture, subresource: u32, row_pitch: u32, slice_pitch: u32) -> usize {
        let levels = texture.layout.mips.len().max(1);
        let m = &texture.layout.mips[subresource as usize % levels];
        let row = m.width_elements as usize * texture.layout.element_bytes as usize;
        let row_pitch = if row_pitch == 0 {
            row
        } else {
            row_pitch as usize
        };
        let depth = if texture.spec.dimension == Dimension::D3 {
            m.padded_depth.max(1) as usize
        } else {
            1
        };
        let slice_pitch = if slice_pitch == 0 {
            row_pitch * m.height_elements as usize
        } else {
            slice_pitch as usize
        };
        (depth - 1) * slice_pitch + (m.height_elements as usize - 1) * row_pitch + row
    }

    fn valid_subresource(texture: &Texture, plane: u32, subresource: u32) -> bool {
        let levels = texture.layout.mips.len() as u32;
        plane == 0 && levels != 0 && subresource < levels * texture.layout.slices.max(1)
    }

    /// Slot 8, `CopyIntoSubresource(tiled destination, plane, subresource, row-major source, row pitch,
    /// slice pitch)`: the title tiles its texture data through it, subresource `slice * mips + mip`.
    extern "win64" fn copy_into_subresource(
        this: *mut Computer,
        destination: *mut u8,
        plane: u32,
        subresource: u32,
        source: *const u8,
        row_pitch: u32,
        slice_pitch: u32,
    ) -> i32 {
        let Some(texture) = texture(this) else {
            return E_NOTIMPL;
        };
        if destination.is_null() || source.is_null() {
            return E_POINTER;
        }
        if !valid_subresource(texture, plane, subresource) {
            return E_INVALIDARG;
        }
        let linear = linear_len(texture, subresource, row_pitch, slice_pitch);
        // SAFETY: the caller's source holds the subresource at its pitches and its destination the
        // resource, as the call's contract has it.
        let (source, destination) = unsafe {
            (
                std::slice::from_raw_parts(source, linear),
                std::slice::from_raw_parts_mut(destination, tiled_len(texture)),
            )
        };
        copy_status(copy::copy_into(
            &texture.layout,
            texture.spec.swizzle,
            texture.spec.dimension,
            subresource,
            source,
            row_pitch as usize,
            slice_pitch as usize,
            destination,
        ))
    }

    /// Slot 9, `CopyFromSubresource(row-major destination, plane, subresource, ?, tiled source, row pitch,
    /// slice pitch)`: the title detiles through it; the fourth argument is zero at its only caller.
    extern "win64" fn copy_from_subresource(
        this: *mut Computer,
        destination: *mut u8,
        plane: u32,
        subresource: u32,
        _unmeasured: usize,
        source: *const u8,
        row_pitch: u32,
        slice_pitch: u32,
    ) -> i32 {
        let Some(texture) = texture(this) else {
            return E_NOTIMPL;
        };
        if destination.is_null() || source.is_null() {
            return E_POINTER;
        }
        if !valid_subresource(texture, plane, subresource) {
            return E_INVALIDARG;
        }
        let linear = linear_len(texture, subresource, row_pitch, slice_pitch);
        // SAFETY: as for the other copy.
        let (source, destination) = unsafe {
            (
                std::slice::from_raw_parts(source, tiled_len(texture)),
                std::slice::from_raw_parts_mut(destination, linear),
            )
        };
        copy_status(copy::copy_from(
            &texture.layout,
            texture.spec.swizzle,
            texture.spec.dimension,
            subresource,
            source,
            row_pitch as usize,
            slice_pitch as usize,
            destination,
        ))
    }

    /// Slot 10, `GetResourceTiling(tiles, packed mips, tile shape, subresource count, first, tilings)`, as
    /// `ID3D12Device::GetResourceTiling`; any pointer may be null.
    extern "win64" fn get_resource_tiling(
        this: *mut Computer,
        tiles: *mut u32,
        packed: *mut abi::PackedMipInfo,
        shape: *mut abi::TileShape,
        count: *mut u32,
        first: u32,
        tilings: *mut abi::SubresourceTilingOut,
    ) -> i32 {
        let Some(texture) = texture(this) else {
            return E_NOTIMPL;
        };
        let tiling = match tiling::resource_tiling(&texture.spec) {
            Ok(tiling) => tiling,
            Err(error) => {
                note(format!("xg_xs: GetResourceTiling: {error}"));
                return describe(&error);
            }
        };
        // SAFETY: each pointer, when not null, is a writable structure of the caller's.
        unsafe {
            if !tiles.is_null() {
                tiles.write_unaligned(tiling.total_tiles);
            }
            if !packed.is_null() {
                packed.write_unaligned(abi::packed_mip_info(&tiling));
            }
            if !shape.is_null() {
                shape.write_unaligned(abi::tile_shape(&tiling));
            }
            if !count.is_null() {
                let room = count.read_unaligned() as usize;
                let from = (first as usize).min(tiling.subresources.len());
                let given = room.min(tiling.subresources.len() - from);
                if !tilings.is_null() {
                    for (i, entry) in tiling.subresources[from..from + given].iter().enumerate() {
                        tilings
                            .add(i)
                            .write_unaligned(abi::subresource_tiling(entry));
                    }
                }
                count.write_unaligned(given as u32);
            }
        }
        S_OK
    }

    extern "win64" fn unknown<const SLOT: usize>(_this: *mut Computer) -> i32 {
        if UNKNOWN_SLOTS.fetch_or(1 << SLOT, Ordering::Relaxed) & (1 << SLOT) == 0 {
            note(format!(
                "xg_xs: texture computer slot {SLOT} has no known meaning; E_NOTIMPL"
            ));
        }
        E_NOTIMPL
    }

    fn vtable() -> &'static [usize; SLOTS] {
        static TABLE: std::sync::OnceLock<[usize; SLOTS]> = std::sync::OnceLock::new();
        TABLE.get_or_init(|| {
            let mut table = [0usize; SLOTS];
            macro_rules! unknown_slots {
                ($($n:literal),*) => { $( table[$n] = unknown::<$n> as *const () as usize; )* };
            }
            unknown_slots!(
                7, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30,
                31
            );
            table[0] = add_ref as *const () as usize;
            table[1] = release as *const () as usize;
            table[2] = get_resource_layout as *const () as usize;
            table[3] = get_resource_size_bytes as *const () as usize;
            table[4] = get_base_alignment_bytes as *const () as usize;
            table[5] = get_mip_layout as *const () as usize;
            table[6] = get_texel_element_offset_bytes as *const () as usize;
            table[8] = copy_into_subresource as *const () as usize;
            table[9] = copy_from_subresource as *const () as usize;
            table[10] = get_resource_tiling as *const () as usize;
            table
        })
    }

    /// What a failed creation stores for callers that call through the object without checking.
    static EMPTY: std::sync::OnceLock<usize> = std::sync::OnceLock::new();

    fn empty() -> *mut Computer {
        let at = *EMPTY.get_or_init(|| {
            Box::into_raw(Box::new(Computer {
                vtable: vtable(),
                references: AtomicU32::new(1 << 30),
                texture: None,
            })) as usize
        });
        at as *mut Computer
    }

    fn describe(error: &LayoutError) -> i32 {
        match error {
            LayoutError::Unsupported(_) => E_NOTIMPL,
            _ => E_INVALIDARG,
        }
    }

    /// # Safety
    /// `desc` points at a texture description and `out` at a pointer-sized slot.
    pub unsafe extern "win64" fn create_texture_computer(
        desc: *const TextureDesc,
        out: *mut *mut Computer,
    ) -> i32 {
        if out.is_null() {
            return E_POINTER;
        }
        // Two measured callers use `*out` whatever the result, so a failure leaves an object that answers
        // `E_NOTIMPL` instead of null.
        // SAFETY: `out` is writable.
        unsafe { *out = empty() };
        if desc.is_null() {
            return E_POINTER;
        }
        // SAFETY: the description is a stack structure of the caller's, at least this large.
        let desc = unsafe { desc.read_unaligned() };
        if desc.sample_count > 1 {
            note("xg_xs: multisampled texture layouts are not computed".into());
            return E_NOTIMPL;
        }
        let swizzle = desc.explicit_mode().unwrap_or_else(|| {
            layout::suggest_swizzle_mode(&desc.spec(SwizzleMode::SW_4KB_S), desc.bind_flags())
        });
        let spec = desc.spec(swizzle);
        match layout::compute_slice_major(&spec) {
            Ok(layout) => {
                let computer = Box::into_raw(Box::new(Computer {
                    vtable: vtable(),
                    references: AtomicU32::new(1),
                    texture: Some(Texture {
                        layout,
                        spec,
                        dimension: desc.dimension,
                    }),
                }));
                // SAFETY: `out` is writable.
                unsafe { *out = computer };
                S_OK
            }
            Err(error) => {
                note(format!("xg_xs: XGCreateTextureComputer: {error}"));
                describe(&error)
            }
        }
    }

    /// # Safety
    /// `desc` points at a texture description and `mode` at a 32-bit slot, which is the description's layout
    /// field: the title passes `desc + 0x2c` and stores nothing after the call.
    pub unsafe extern "win64" fn suggest_swizzle_mode(
        desc: *const TextureDesc,
        _flags: u32,
        mode: *mut u32,
    ) -> i32 {
        if desc.is_null() || mode.is_null() {
            return E_POINTER;
        }
        // SAFETY: as above.
        let desc = unsafe { desc.read_unaligned() };
        let spec = desc.spec(SwizzleMode::SW_4KB_S);
        if layout::format_info(spec.format).is_none() || spec.width == 0 || spec.height == 0 {
            return E_INVALIDARG;
        }
        let chosen = layout::suggest_swizzle_mode(&spec, desc.bind_flags());
        // SAFETY: `mode` is writable.
        unsafe { *mode = LAYOUT_MODE_BIT | chosen.0 };
        note_once(
            &SUGGEST_NOTE,
            "xg_xs: XGSuggestSwizzleMode chose by its own rule (the console's is unmeasured); it is written as 0x100 | mode, the layout field's form",
        );
        S_OK
    }
}

use crate::Shim;

pub fn shims() -> Vec<Shim> {
    #[cfg(windows)]
    {
        vec![
            Shim {
                dll: "xg_xs.dll",
                name: "XGCreateTextureComputer",
                address: imp::create_texture_computer as *const () as usize,
            },
            Shim {
                dll: "xg_xs.dll",
                name: "XGSuggestSwizzleMode",
                address: imp::suggest_swizzle_mode as *const () as usize,
            },
        ]
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}
