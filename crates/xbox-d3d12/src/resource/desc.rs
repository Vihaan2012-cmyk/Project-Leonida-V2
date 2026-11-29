//! `D3D12_RESOURCE_DESC` as the game fills it, and what it takes to hold one.

use crate::descriptor::format::{self, Format};

use super::layout::{self, ArrayLayout, CompactLayout, LayoutError};
use super::tiling::{TileMode, swizzle};

pub const KIB: u64 = 1024;
pub const BUFFER_ALIGNMENT: u64 = 64 * KIB;
/// The small placement a texture may ask for in its description's alignment. The title asks for it for every
/// texture of at most about 512 KiB and lays those out in 4 KiB tiles (layout `0x105`); it sizes their reads from
/// the answer, and when the answer came back 64 KiB it read 64 KiB where its packs hold 4 KiB, and stopped on its
/// own check of compressed block bounds.
pub const SMALL_ALIGNMENT: u64 = 4 * KIB;
pub const MSAA_ALIGNMENT: u64 = 4 * 1024 * KIB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    Buffer,
    Texture1D,
    Texture2D,
    Texture3D,
}

impl Dimension {
    pub fn from_raw(raw: u32) -> Option<Dimension> {
        Some(match raw {
            1 => Dimension::Buffer,
            2 => Dimension::Texture1D,
            3 => Dimension::Texture2D,
            4 => Dimension::Texture3D,
            _ => return None,
        })
    }
}

/// `D3D12_TEXTURE_LAYOUT` and the console's swizzle values, which the title passes in the same field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Left to the implementation: a buffer is linear, a texture takes the console's tiling.
    Unknown,
    RowMajor,
    Undefined64K,
    Standard64K,
    /// `0x100 | swizzle mode` (`tiling::swizzle`). The title writes `0x100` for a linear texture, `0x100 | byte`
    /// for the swizzle byte of a texture's header, `0x102` for a 1D texture the GPU writes, `0x10a` for a sparse
    /// texture, and what `XGSuggestSwizzleMode` answers when the byte is 0xff.
    Swizzle(u8),
}

/// Where a texture's bytes are and how they are arranged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Storage {
    /// Rows of blocks `GetCopyableFootprints` apart.
    RowMajor,
    Tiled(TileMode),
    /// A swizzle mode this layer has no equations for.
    Unsupported(u8),
}

const SWIZZLE_FIELD: u32 = 0x100;

impl Layout {
    pub fn from_raw(raw: u32) -> Option<Layout> {
        Some(match raw {
            0 => Layout::Unknown,
            1 => Layout::RowMajor,
            2 => Layout::Undefined64K,
            3 => Layout::Standard64K,
            r if r & !0xFF == SWIZZLE_FIELD => Layout::Swizzle((r & 0xFF) as u8),
            _ => return None,
        })
    }

    pub fn raw(self) -> u32 {
        match self {
            Layout::Unknown => 0,
            Layout::RowMajor => 1,
            Layout::Undefined64K => 2,
            Layout::Standard64K => 3,
            Layout::Swizzle(mode) => SWIZZLE_FIELD | u32::from(mode),
        }
    }
}

pub const ALLOW_RENDER_TARGET: u32 = 0x1;
pub const ALLOW_DEPTH_STENCIL: u32 = 0x2;
pub const ALLOW_UNORDERED_ACCESS: u32 = 0x4;
pub const DENY_SHADER_RESOURCE: u32 = 0x8;
pub const ALLOW_SIMULTANEOUS_ACCESS: u32 = 0x20;
/// The bits the public enum defines; the console adds more above them.
pub const PC_FLAGS: u32 = 0x1FF;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceDesc {
    pub dimension: Dimension,
    pub alignment: u64,
    pub width: u64,
    pub height: u32,
    pub depth_or_array_size: u32,
    /// 0 asks for the full chain.
    pub mip_levels: u32,
    pub format: u32,
    pub sample_count: u32,
    pub sample_quality: u32,
    pub layout: Layout,
    pub flags: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DescError {
    #[error("DXGI format {0} is not a format of this layer")]
    Format(u32),
    #[error("a buffer has format UNKNOWN, one mip, one sample and no height")]
    Buffer,
    #[error("a {0}x{1} texture is empty")]
    Empty(u64, u32),
    #[error("{0}")]
    Layout(#[from] LayoutError),
    #[error("{0} is larger than the layer supports")]
    TooLarge(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocationInfo {
    pub size: u64,
    pub alignment: u64,
}

impl ResourceDesc {
    pub fn buffer(size: u64) -> ResourceDesc {
        ResourceDesc {
            dimension: Dimension::Buffer,
            alignment: 0,
            width: size,
            height: 1,
            depth_or_array_size: 1,
            mip_levels: 1,
            format: format::dxgi::UNKNOWN,
            sample_count: 1,
            sample_quality: 0,
            layout: Layout::RowMajor,
            flags: 0,
        }
    }

    pub fn texture_2d(format: u32, width: u32, height: u32, mips: u32) -> ResourceDesc {
        ResourceDesc {
            dimension: Dimension::Texture2D,
            alignment: 0,
            width: u64::from(width),
            height,
            depth_or_array_size: 1,
            mip_levels: mips,
            format,
            sample_count: 1,
            sample_quality: 0,
            layout: Layout::Swizzle(swizzle::SW_64KB_D),
            flags: 0,
        }
    }

    pub fn is_buffer(&self) -> bool {
        self.dimension == Dimension::Buffer
    }

    pub fn format_info(&self) -> Result<&'static Format, DescError> {
        format::format(self.format).ok_or(DescError::Format(self.format))
    }

    /// The format the GPU image is made in: `format_info`, except that a depth buffer named by a typeless or plain
    /// 16- or 32-bit format (a depth-stencil view gives it its meaning) is made as the depth format of that size.
    /// Made as the colour format, the image could not be a depth attachment, and clearing it as one faulted.
    pub fn image_format_info(&self) -> Result<&'static Format, DescError> {
        let info = self.format_info()?;
        if !self.has_flag(ALLOW_DEPTH_STENCIL) || info.kind != format::Kind::Color {
            return Ok(info);
        }
        let depth = match self.format {
            format::dxgi::R16_TYPELESS | format::dxgi::R16_UNORM => format::dxgi::D16_UNORM,
            format::dxgi::R32_TYPELESS | format::dxgi::R32_FLOAT => format::dxgi::D32_FLOAT,
            _ => return Ok(info),
        };
        format::format(depth).ok_or(DescError::Format(depth))
    }

    pub fn has_flag(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    /// A texture that asks for 4 KiB placement with its layout left open, which the title does for every texture of
    /// at most 64 KiB of texels: the console lays those out in 4 KiB tiles, which is how the title's packs hold them
    /// and how it sizes their streamed reads. One the GPU renders to keeps the 64 KiB tiling.
    pub fn small_placement(&self) -> bool {
        self.alignment == SMALL_ALIGNMENT
            && !self.is_buffer()
            && self.sample_count <= 1
            && !self.has_flag(ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL)
    }

    /// A texture only sampled: nothing renders to it or writes it from a shader, so its game memory is read only
    /// once, to make its image.
    pub fn detiles_for_sampling(&self) -> bool {
        !self.is_buffer()
            && !self.has_flag(ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL | ALLOW_UNORDERED_ACCESS)
    }

    pub fn depth(&self) -> u32 {
        if self.dimension == Dimension::Texture3D {
            self.depth_or_array_size.max(1)
        } else {
            1
        }
    }

    pub fn array_size(&self) -> u32 {
        if self.dimension == Dimension::Texture3D {
            1
        } else {
            self.depth_or_array_size.max(1)
        }
    }

    /// The mips the resource has: the full chain when the description left it open.
    pub fn mips(&self) -> u32 {
        if self.is_buffer() {
            return 1;
        }
        let largest = (self.width as u32).max(self.height).max(self.depth());
        let full = 32 - largest.max(1).leading_zeros();
        if self.mip_levels == 0 {
            full
        } else {
            self.mip_levels.min(full)
        }
    }

    pub fn subresources(&self) -> u32 {
        self.mips() * self.array_size()
    }

    /// Checked once at creation, so the rest can rely on the fields.
    pub fn validate(&self) -> Result<(), DescError> {
        if self.is_buffer() {
            if self.format != format::dxgi::UNKNOWN
                || self.sample_count > 1
                || self.height > 1
                || self.depth_or_array_size > 1
            {
                return Err(DescError::Buffer);
            }
            return Ok(());
        }
        let info = self.format_info()?;
        if self.width == 0 || self.height == 0 {
            return Err(DescError::Empty(self.width, self.height));
        }
        if self.width > 16384 || self.height > 16384 {
            return Err(DescError::TooLarge("a texture"));
        }
        if info.kind == format::Kind::StencilPlane || info.kind == format::Kind::DepthPlane {
            return Err(DescError::Format(self.format));
        }
        Ok(())
    }

    /// How the texture's memory is arranged. A volume, a multisampled texture and the PC's own layouts are read
    /// as rows; a texture the title left the layout of takes the 64 KiB tiling, or the 4 KiB one when it asks for
    /// small placement and nothing renders to it (`small_placement`).
    pub fn storage(&self) -> Storage {
        if self.is_buffer() || self.dimension == Dimension::Texture3D || self.sample_count > 1 {
            return Storage::RowMajor;
        }
        match self.layout {
            Layout::RowMajor | Layout::Standard64K => Storage::RowMajor,
            Layout::Unknown if self.small_placement() => Storage::Tiled(TileMode::Sw4kS),
            Layout::Unknown | Layout::Undefined64K => Storage::Tiled(TileMode::Sw64kD),
            Layout::Swizzle(swizzle::LINEAR) => Storage::RowMajor,
            Layout::Swizzle(number) => match TileMode::from_swizzle(number) {
                Some(mode) => Storage::Tiled(mode),
                None => Storage::Unsupported(number),
            },
        }
    }

    /// The mode a tiled texture is stored in; the 64 KiB one for modes this layer cannot detile, which is only
    /// used to size their memory.
    pub fn tile_mode(&self) -> TileMode {
        match self.storage() {
            Storage::Tiled(mode) => mode,
            _ => TileMode::Sw64kD,
        }
    }

    /// Whether the texture is kept in a tiled layout this layer can detile.
    pub fn is_tiled(&self) -> bool {
        matches!(self.storage(), Storage::Tiled(_))
    }

    /// The compact mip chain of a tiled 2D texture (one slice).
    pub fn compact_layout(&self) -> Result<CompactLayout, DescError> {
        let info = self.format_info()?;
        Ok(layout::compact_layout(
            self.tile_mode(),
            self.width as u32,
            self.height,
            self.mips(),
            info.bytes,
            info.block[0],
        )?)
    }

    pub fn array_layout(&self) -> Result<ArrayLayout, DescError> {
        let info = self.format_info()?;
        Ok(layout::array_layout(
            self.tile_mode(),
            self.width as u32,
            self.height,
            self.array_size(),
            self.mips(),
            info.bytes,
            info.block[0],
        )?)
    }

    /// A volume's bytes in the console's thick tiles, which its packs hold: every mip padded to whole tiles of the
    /// GFX10 thick block (addrlib's `Block1K_3d`, doubled in height and depth for 4 KiB and quadrupled for 64 KiB).
    /// Measured on the package's three volumes (one mip each, 4 KiB tiles): R16 256x32x8 takes 256 KiB and
    /// RGBA16F 32x32x32 and 32x64x32 their texels; the title reads the whole of one, and a smaller answer stopped it
    /// on its check of compressed block bounds. `D` modes (thin) and 256-byte tiles are left to the row-major sum.
    fn thick_volume_bytes(&self, info: &Format) -> Option<u64> {
        if self.dimension != Dimension::Texture3D || info.block[0] != info.block[1] {
            return None;
        }
        let Layout::Swizzle(number) = self.layout else {
            return None;
        };
        let scale: [u32; 3] = match number {
            4 | 5 | 7 | 20 | 21 | 23 => [0, 1, 1],
            8 | 9 | 11 | 16 | 17 | 19 | 24 | 25 | 27 => [2, 2, 2],
            _ => return None,
        };
        const BLOCK_1K: [[u32; 3]; 5] = [[16, 8, 8], [8, 8, 8], [8, 8, 4], [8, 4, 4], [4, 4, 4]];
        if !info.bytes.is_power_of_two() || info.bytes > 16 {
            return None;
        }
        let base = BLOCK_1K[info.bytes.trailing_zeros() as usize];
        let tile = [0, 1, 2].map(|i| base[i] << scale[i]);
        let tile_bytes = u64::from(tile[0] * tile[1] * tile[2] * info.bytes);
        let extent = [
            (self.width as u32).div_ceil(info.block[0]),
            self.height.div_ceil(info.block[1]),
            self.depth(),
        ];
        Some(
            (0..self.mips())
                .map(|mip| {
                    [0, 1, 2]
                        .map(|i| u64::from((extent[i] >> mip).max(1).div_ceil(tile[i])))
                        .iter()
                        .product::<u64>()
                        * tile_bytes
                })
                .sum(),
        )
    }

    /// Bytes and alignment of the memory it needs.
    pub fn allocation_info(&self) -> Result<AllocationInfo, DescError> {
        self.validate()?;
        if self.is_buffer() {
            return Ok(AllocationInfo {
                size: self.width.next_multiple_of(BUFFER_ALIGNMENT),
                alignment: BUFFER_ALIGNMENT,
            });
        }
        let info = self.format_info()?;
        let small = self.alignment == SMALL_ALIGNMENT
            && match self.storage() {
                Storage::RowMajor => true,
                Storage::Tiled(mode) => mode.tile_bytes() <= SMALL_ALIGNMENT,
                Storage::Unsupported(mode) => (swizzle::SW_256B_S..=7).contains(&mode),
            };
        let alignment = if self.sample_count > 1 {
            MSAA_ALIGNMENT
        } else if small {
            SMALL_ALIGNMENT
        } else {
            self.alignment.max(BUFFER_ALIGNMENT)
        };
        let bytes = if let Some(bytes) = self.thick_volume_bytes(info) {
            bytes
        } else if self.storage() != Storage::RowMajor
            && info.block[0] == info.block[1]
            && info.bytes.is_power_of_two()
            && info.bytes <= 16
        {
            if self.array_size() > 1 {
                self.array_layout()?.size
            } else {
                self.compact_layout()?.size
            }
        } else {
            let (_, total) = layout::row_major_footprints(
                self.width as u32,
                self.height,
                self.depth(),
                self.mips(),
                self.array_size(),
                info.block,
                info.bytes,
            );
            total
        };
        let samples = u64::from(self.sample_count.max(1));
        Ok(AllocationInfo {
            size: (bytes * samples).next_multiple_of(alignment),
            alignment,
        })
    }
}
